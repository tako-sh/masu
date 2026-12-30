// Apple Silicon VM. The Rust controller owns the private listener on stdin.
// One connection per command or forwarded TCP stream. No guest TCP control port.
import Darwin
import Foundation
import Virtualization

func fail(_ reason: Any) -> Never {
    FileHandle.standardError.write(Data("masu-vm: \(reason)\n".utf8))
    exit(1)
}

func blocking(_ fd: Int32) {
    _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) & ~O_NONBLOCK)
}

func sendAll(_ fd: Int32, _ data: UnsafeRawBufferPointer) -> Bool {
    var offset = 0
    while offset < data.count {
        let n = Darwin.write(fd, data.baseAddress!.advanced(by: offset), data.count - offset)
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { return false }
        offset += n
    }
    return true
}

func pump(_ source: Int32, _ target: Int32) {
    var data = [UInt8](repeating: 0, count: 64 * 1024)
    defer { shutdown(target, SHUT_WR) }
    while true {
        let n = data.withUnsafeMutableBytes { Darwin.read(source, $0.baseAddress, $0.count) }
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { break }
        if !data[0..<n].withUnsafeBytes({ sendAll(target, $0) }) {
            shutdown(source, SHUT_RD)
            break
        }
    }
}

func readExact(_ fd: Int32, _ size: Int) throws -> Data {
    var data = Data(count: size)
    try data.withUnsafeMutableBytes { buffer in
        var offset = 0
        while offset < size {
            let n = Darwin.read(fd, buffer.baseAddress!.advanced(by: offset), size - offset)
            if n < 0 && errno == EINTR { continue }
            if n <= 0 { throw CocoaError(.fileReadCorruptFile) }
            offset += n
        }
    }
    return data
}

final class Machine: NSObject, VZVirtualMachineDelegate {
    let vm: VZVirtualMachine
    let incoming = DispatchSource.makeReadSource(fileDescriptor: STDIN_FILENO, queue: .main)
    let parent = DispatchSource.makeProcessSource(identifier: getppid(), eventMask: .exit, queue: .main)
    let terminate = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
    var shares: [String: VZSharedDirectory] = [:]
    var stopping = false

    override init() {
        let root = Bundle.main.executableURL!.deletingLastPathComponent().appendingPathComponent("guest")
        let local = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
        let boot = VZLinuxBootLoader(kernelURL: root.appendingPathComponent("kernel"))
        boot.initialRamdiskURL = root.appendingPathComponent("initrd")
        boot.commandLine = "console=hvc0 root=/dev/vda rw rootwait quiet panic=1"
        let config = VZVirtualMachineConfiguration()
        config.bootLoader = boot
        config.cpuCount = min(4, ProcessInfo.processInfo.activeProcessorCount)
        config.memorySize = 2 * 1024 * 1024 * 1024
        config.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
        config.memoryBalloonDevices = [VZVirtioTraditionalMemoryBalloonDeviceConfiguration()]
        config.socketDevices = [VZVirtioSocketDeviceConfiguration()]
        let network = VZVirtioNetworkDeviceConfiguration()
        network.attachment = VZNATNetworkDeviceAttachment()
        config.networkDevices = [network]
        let serial = VZVirtioConsoleDeviceSerialPortConfiguration()
        serial.attachment = VZFileHandleSerialPortAttachment(fileHandleForReading: nil, fileHandleForWriting: .standardError)
        config.serialPorts = [serial]
        let contexts = VZVirtioFileSystemDeviceConfiguration(tag: "masu")
        contexts.share = VZMultipleDirectoryShare(directories: [:])
        config.directorySharingDevices = [contexts]

        do {
            let system = local.appendingPathComponent("system.img")
            let data = local.appendingPathComponent("data.img")
            let files = FileManager.default
            // A fresh APFS clone of the system disk on every boot. Only the
            // user data disk lives across restarts and guest upgrades.
            if files.fileExists(atPath: system.path) { try files.removeItem(at: system) }
            try files.copyItem(at: root.appendingPathComponent("root.img"), to: system)
            try files.setAttributes([.posixPermissions: 0o600], ofItemAtPath: system.path)
            if !files.fileExists(atPath: data.path) {
                let fd = open(data.path, O_CREAT | O_WRONLY | O_EXCL, 0o600)
                guard fd >= 0 else { fail("cannot create guest disk") }
                defer { close(fd) }
                guard ftruncate(fd, 32 * 1024 * 1024 * 1024) == 0 else { fail("cannot size guest disk") }
            }
            config.storageDevices = try [system, data].map { url in
                let disk = try VZDiskImageStorageDeviceAttachment(url: url, readOnly: false)
                return VZVirtioBlockDeviceConfiguration(attachment: disk)
            }
            try config.validate()
        } catch { fail(error) }
        vm = VZVirtualMachine(configuration: config)
        super.init()
        vm.delegate = self
    }

    func start() {
        parent.setEventHandler { self.stop() }
        terminate.setEventHandler { self.stop() }
        parent.resume()
        terminate.resume()
        vm.start { result in
            if case .failure(let error) = result { fail(error) }
            self.incoming.setEventHandler { self.acceptClient() }
            self.incoming.resume()
        }
    }

    func stop() {
        if stopping { return }
        stopping = true
        do { try vm.requestStop() } catch { fail(error) }
    }

    func guestDidStop(_ virtualMachine: VZVirtualMachine) { exit(0) }
    func virtualMachine(_ virtualMachine: VZVirtualMachine, didStopWithError error: Error) { fail(error) }

    func acceptClient() {
        let fd = accept(STDIN_FILENO, nil, nil)
        guard fd >= 0 else { return }
        blocking(fd)
        DispatchQueue.global().async {
            do {
                let count = try readExact(fd, 4).reduce(0) { ($0 << 8) + Int($1) }
                guard count > 0, count <= 32768 else { close(fd); return }
                let request = try JSONDecoder().decode([String]?.self, from: readExact(fd, count))
                DispatchQueue.main.async { self.attach(fd, request) }
            } catch { close(fd) }
        }
    }

    func attach(_ client: Int32, _ request: [String]?) {
        guard !stopping, let device = vm.socketDevices.first as? VZVirtioSocketDevice,
              let fs = vm.directorySharingDevices.first as? VZVirtioFileSystemDevice
        else { close(client); return }
        if let args = request {
            guard args.count == 2, args[0].hasPrefix("project-"), !args[0].contains("/"),
                  shares[args[0]] == nil else { close(client); return }
            shares[args[0]] = VZSharedDirectory(url: URL(fileURLWithPath: args[1]), readOnly: true)
            fs.share = VZMultipleDirectoryShare(directories: shares)
        }
        let cleanup = {
            close(client)
            if let args = request {
                self.shares.removeValue(forKey: args[0])
                fs.share = VZMultipleDirectoryShare(directories: self.shares)
            }
        }
        device.connect(toPort: 4050) { result in
            guard case .success(let connection) = result else { cleanup(); return }
            let guest = connection.fileDescriptor
            blocking(guest)
            var ready: UInt8 = 1
            guard Darwin.write(client, &ready, 1) == 1 else { cleanup(); return }
            let workers = DispatchGroup()
            DispatchQueue.global().async(group: workers) { pump(client, guest) }
            DispatchQueue.global().async(group: workers) { pump(guest, client) }
            workers.notify(queue: .main) { withExtendedLifetime(connection, cleanup) }
        }
    }
}

if CommandLine.arguments.dropFirst().first == "--check" {
    print("Virtualization.framework supported: \(VZVirtualMachine.isSupported)")
    exit(0)
}
signal(SIGPIPE, SIG_IGN)
signal(SIGTERM, SIG_IGN)
if !VZVirtualMachine.isSupported { fail("hardware virtualization is unavailable") }
let machine = Machine()
machine.start()
dispatchMain()
