// SPDX-License-Identifier: GPL-2.0-only
// VirtioFS has no host-to-guest inotify transport. The VM bridge opens
// the changed file (or its parent for dirent events) with O_PATH.
#include <linux/file.h>
#include <linux/fsnotify.h>
#include <linux/magic.h>
#include <linux/miscdevice.h>
#include <linux/module.h>

static ssize_t relay(struct file *dev, const char __user *buf, size_t len,
                     loff_t *pos)
{
    struct {
        int fd;
        char kind;
        char name[NAME_MAX + 1];
    } event = {};
    size_t header = offsetof(typeof(event), name);
    struct file *file;
    struct inode *inode;
    ssize_t result = -EINVAL;

    if (len < header || len > header + NAME_MAX)
        return -EINVAL;
    if (copy_from_user(&event, buf, len))
        return -EFAULT;
    file = fget_raw(event.fd);
    if (!file)
        return -EBADF;
    inode = file_inode(file);
    if (inode->i_sb->s_magic != FUSE_SUPER_MAGIC)
        goto out;
    if (event.kind == 'm' && len == header && S_ISREG(inode->i_mode)) {
        fsnotify_parent(file->f_path.dentry, FS_MODIFY, &file->f_path,
                        FSNOTIFY_EVENT_PATH);
        fsnotify_parent(file->f_path.dentry, FS_CLOSE_WRITE, &file->f_path,
                        FSNOTIFY_EVENT_PATH);
    } else if (S_ISDIR(inode->i_mode) && len > header) {
        struct qstr name = QSTR_INIT(event.name, len - header);
        u32 mask;

        if (strchr(event.name, '/') || strlen(event.name) != name.len)
            goto out;
        switch (event.kind) {
        case 'c': mask = FS_CREATE; break;
        case 'C': mask = FS_CREATE | FS_ISDIR; break;
        case 'd': mask = FS_DELETE; break;
        case 'D': mask = FS_DELETE | FS_ISDIR; break;
        default: goto out;
        }
        fsnotify_name(mask, inode, FSNOTIFY_EVENT_INODE, inode, &name, 0);
    } else {
        goto out;
    }
    result = len;
out:
    fput(file);
    return result;
}

static const struct file_operations ops = {
    .owner = THIS_MODULE,
    .write = relay,
};
static struct miscdevice device = {
    .minor = MISC_DYNAMIC_MINOR,
    .name = "roka-notify",
    .fops = &ops,
    .mode = 0200,
};
module_misc_device(device);
MODULE_DESCRIPTION("Guest VirtioFS file event relay");
MODULE_LICENSE("GPL");
