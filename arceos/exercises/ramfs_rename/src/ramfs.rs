// 本题的改动**不在这个文件里**，理由是用挂载表实测出来的：`myfs` 只替换根 fs，
// `/tmp` 仍由 `modules/axfs/src/root.rs` 里 `mount("/tmp", mounts::ramfs())` 挂上
// vendored 的 `axfs_ramfs`，而 `DirNode` 没覆盖 `rename`，默认实现直接 `Unsupported`。
// 判据：编出来的 ELF 里有 "failed to mount ramfs at /tmp" 这条字符串 ⇒ 该挂载确实生效。
// 所以换名逻辑落在 `arceos/axfs_ramfs/src/dir.rs`，这里保持课程给的形状。
extern crate alloc;

use alloc::sync::Arc;
use axfs_ramfs::RamFileSystem;
use axfs_vfs::VfsOps;
use std::os::arceos::api::fs::{AxDisk, MyFileSystemIf};

struct MyFileSystemIfImpl;

#[crate_interface::impl_interface]
impl MyFileSystemIf for MyFileSystemIfImpl {
    fn new_myfs(_disk: AxDisk) -> Arc<dyn VfsOps> {
        Arc::new(RamFileSystem::new())
    }
}
