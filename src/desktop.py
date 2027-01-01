"""Optional local container manager. Only the installed Roka CLI talks to the engine."""

import json
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

try:
    import tkinter as tk
    from tkinter import ttk
except ImportError:
    sys.exit("Roka Desktop requires Python 3 with Tk. Install python3-tk or python-tk.")


def run(*args):
    result = subprocess.run(
        [sys.argv[1], *args],
        check=False,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=95,
        text=True,
        errors="replace",
    )
    if result.returncode:
        raise RuntimeError(result.stdout.strip() or f"Exit code {result.returncode}")
    return result.stdout


def rows(tasks, query):
    for task in tasks:
        if (
            query.casefold()
            not in f"{task['name']} {task['image']} {task['id']}".casefold()
        ):
            continue
        ports = [
            f"{host} → {target}{suffix}"
            for key, suffix in [("ports", ""), ("udp_ports", "/udp")]
            for host, target in task.get(key, [])
        ]
        yield task["id"], (task["name"], task["state"], task["image"], ", ".join(ports))


class Desktop:
    def __init__(self, root, command=run):
        self.root, self.command = root, command
        self.tasks = []
        self.worker = ThreadPoolExecutor(max_workers=1)
        self.busy = False
        self.selected = None
        self.timer = None
        root.title("Roka")
        root.geometry("940x610")
        root.minsize(680, 460)
        style = ttk.Style(root)
        style.configure("Treeview", rowheight=31)
        body = ttk.Frame(root, padding=20)
        body.pack(fill="both", expand=True)
        bar = ttk.Frame(body)
        bar.pack(fill="x", pady=(0, 14))
        ttk.Label(bar, text="Containers", font=("Helvetica", 20, "bold")).pack(
            side="left"
        )
        self.count = ttk.Label(bar)
        self.count.pack(side="left", padx=16)
        ttk.Button(bar, text="Refresh", command=self.refresh).pack(side="right")
        self.query = tk.StringVar()
        ttk.Entry(bar, textvariable=self.query, width=23).pack(side="right", padx=8)
        ttk.Label(bar, text="Filter").pack(side="right")
        self.query.trace_add("write", lambda *_: self.render())
        split = ttk.Panedwindow(body, orient="vertical")
        split.pack(fill="both", expand=True)
        top = ttk.Frame(split)
        split.add(top, weight=3)
        columns = {"Name": 220, "State": 106, "Image": 310, "Ports": 182}
        self.table = ttk.Treeview(
            top, columns=list(columns), show="headings", selectmode="browse", height=7
        )
        for col, width in columns.items():
            self.table.heading(col, text=col, anchor="w")
            self.table.column(col, width=width, minwidth=64)
        scroll = ttk.Scrollbar(top, command=self.table.yview)
        self.table.configure(yscrollcommand=scroll.set)
        scroll.pack(side="right", fill="y")
        self.table.pack(fill="both", expand=True)
        self.table.bind("<<TreeviewSelect>>", self.selection)
        detail = ttk.Frame(split)
        split.add(detail, weight=2)
        tools = ttk.Frame(detail)
        tools.pack(fill="x", pady=10)
        self.title = ttk.Label(
            tools, text="Select a container", font=("Helvetica", 13, "bold")
        )
        self.title.pack(side="left")
        self.buttons = {}
        for action in ["Stop", "Start", "Stats", "Health", "Logs"]:
            button = ttk.Button(
                tools,
                text=action,
                state="disabled",
                command=lambda a=action: self.action(a),
            )
            button.pack(side="right", padx=2)
            self.buttons[action] = button
        self.output = tk.Text(
            detail,
            height=9,
            wrap="word",
            bg="#142330",
            fg="#e4edf4",
            font="TkFixedFont",
            padx=14,
            pady=12,
            relief="flat",
            state="disabled",
        )
        self.output.pack(fill="both", expand=True)
        self.status = ttk.Label(body, anchor="w")
        self.status.pack(fill="x", pady=(10, 0))
        self.refresh()

    def show(self, text):
        self.output.configure(state="normal")
        self.output.delete("1.0", "end")
        self.output.insert("end", text)
        self.output.configure(state="disabled")

    def render(self):
        matches = dict(rows(self.tasks, self.query.get()))
        for item in self.table.get_children():
            if item not in matches:
                self.table.delete(item)
        for key, values in matches.items():
            if self.table.exists(key):
                self.table.item(key, values=values)
            else:
                self.table.insert("", "end", iid=key, values=values)
        self.count.configure(
            text=f"{sum(t['state'] == 'running' for t in self.tasks)} running · {len(self.tasks)} total"
        )
        self.selection()

    def selection(self, *_):
        key = next(iter(self.table.selection()), None)
        if self.selected != key:
            self.selected = key
            self.show("")
        name, state = (
            self.table.item(key, "values")[:2] if key else ("Select a container", "")
        )
        self.title.configure(text=name[:40])
        for label, button in self.buttons.items():
            allowed = bool(key and not self.busy)
            if label in ("Stop", "Stats"):
                allowed &= state in ("running", "restarting")
            if label == "Start":
                allowed &= state in ("exited", "created", "stopped")
            button.configure(state="normal" if allowed else "disabled")

    def refresh(self):
        self.action("Refresh")

    def action(self, label):
        key = self.selected
        if self.busy or (not key and label != "Refresh"):
            return
        if self.timer:
            self.root.after_cancel(self.timer)
            self.timer = None
        args = {
            "Refresh": ("ps", "-a", "--json"),
            "Logs": ("logs", "--tail", "150", key),
        }
        self.busy = True
        self.selection()
        self.status.configure(text=f"{label}…")
        job = self.worker.submit(self.command, *args.get(label, (label.lower(), key)))

        def complete():
            if not job.done():
                self.root.after(75, complete)
                return
            self.busy = False
            retry = 5000
            try:
                text = job.result()
                if label == "Refresh":
                    self.tasks = json.loads(text)
                    self.render()
                    self.status.configure(
                        text="Local engine   ·   Refreshes every 5 seconds"
                    )
                elif label in ("Start", "Stop"):
                    self.refresh()
                    return
                elif key == self.selected:
                    if label in ("Stats", "Health"):
                        text = json.dumps(json.loads(text), indent=2)
                    self.show(text.rstrip() or "No output")
                    self.status.configure(text=f"{label}   ·   {key[:12]}")
            except (
                RuntimeError,
                ValueError,
                OSError,
                subprocess.TimeoutExpired,
            ) as error:
                self.status.configure(text=f"{label} failed   ·   {str(error)[:120]}")
                self.show(str(error))
                retry = 15000
            self.selection()
            self.timer = self.root.after(retry, self.refresh)

        complete()


if __name__ == "__main__":
    try:
        window = tk.Tk()
    except tk.TclError as err:
        sys.exit(f"Roka Desktop needs a graphical display. {err}")
    desktop = Desktop(window)
    window.mainloop()
    desktop.worker.shutdown(wait=False, cancel_futures=True)
