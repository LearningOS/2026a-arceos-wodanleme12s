use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::{string::String, vec::Vec};

use axfs_vfs::{VfsDirEntry, VfsNodeAttr, VfsNodeOps, VfsNodeRef, VfsNodeType};
use axfs_vfs::{VfsError, VfsResult};
use spin::RwLock;

use crate::file::FileNode;

/// The directory node in the RAM filesystem.
///
/// It implements [`axfs_vfs::VfsNodeOps`].
pub struct DirNode {
    this: Weak<DirNode>,
    parent: RwLock<Weak<dyn VfsNodeOps>>,
    children: RwLock<BTreeMap<String, VfsNodeRef>>,
}

impl DirNode {
    pub(super) fn new(parent: Option<Weak<dyn VfsNodeOps>>) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            parent: RwLock::new(parent.unwrap_or_else(|| Weak::<Self>::new())),
            children: RwLock::new(BTreeMap::new()),
        })
    }

    pub(super) fn set_parent(&self, parent: Option<&VfsNodeRef>) {
        *self.parent.write() = parent.map_or(Weak::<Self>::new() as _, Arc::downgrade);
    }

    /// Returns a string list of all entries in this directory.
    pub fn get_entries(&self) -> Vec<String> {
        self.children.read().keys().cloned().collect()
    }

    /// Checks whether a node with the given name exists in this directory.
    pub fn exist(&self, name: &str) -> bool {
        self.children.read().contains_key(name)
    }

    /// Creates a new node with the given name and type in this directory.
    pub fn create_node(&self, name: &str, ty: VfsNodeType) -> VfsResult {
        if self.exist(name) {
            log::error!("AlreadyExists {}", name);
            return Err(VfsError::AlreadyExists);
        }
        let node: VfsNodeRef = match ty {
            VfsNodeType::File => Arc::new(FileNode::new()),
            VfsNodeType::Dir => Self::new(Some(self.this.clone())),
            _ => return Err(VfsError::Unsupported),
        };
        self.children.write().insert(name.into(), node);
        Ok(())
    }

    /// Removes a node by the given name in this directory.
    pub fn remove_node(&self, name: &str) -> VfsResult {
        let mut children = self.children.write();
        let node = children.get(name).ok_or(VfsError::NotFound)?;
        if let Some(dir) = node.as_any().downcast_ref::<DirNode>() {
            if !dir.children.read().is_empty() {
                return Err(VfsError::DirectoryNotEmpty);
            }
        }
        children.remove(name);
        Ok(())
    }

    /// Renames `src_name` to `dst_name` **inside this very directory**.
    ///
    /// 只换父表里的键，节点对象本身还是同一个 `Arc`：改名前已经打开的 fd 改名后仍读到
    /// 同一份数据，这是 rename 的别名语义，"读出来另写一份再删源"换不到它。因为条目始终
    /// 留在同一个目录里，孩子的 `parent` 反向指针无需改动；一旦允许跨目录就得同时维护两侧
    /// 父表和孩子父亲，那是另一套语义，本 fs 明确不支持（见 `VfsNodeOps::rename`）。
    fn rename_here(&self, src_name: &str, dst_name: &str) -> VfsResult {
        if src_name == dst_name {
            return Ok(()); // 改名成自己这个名是无操作，不该把条目折腾没
        }
        let mut children = self.children.write();
        let node = children.get(src_name).cloned().ok_or(VfsError::NotFound)?;
        if let Some(dst) = children.get(dst_name) {
            // 覆盖目标按类型把关：目录只能被空目录顶掉，文件与目录不得互相顶替。
            let dst_dir = dst.as_any().downcast_ref::<DirNode>();
            match (node.as_any().is::<DirNode>(), dst_dir) {
                (true, Some(d)) if !d.children.read().is_empty() => {
                    return Err(VfsError::DirectoryNotEmpty)
                }
                (true, None) | (false, Some(_)) => return Err(VfsError::InvalidInput),
                _ => {}
            }
        }
        children.remove(src_name);
        children.insert(dst_name.into(), node);
        Ok(())
    }

    /// Resolve `name` as a directory relative to this one, the same way `create`
    /// and `remove` walk a path: `""`/`.` stay put, `..` goes up.
    fn sub_dir(&self, name: &str) -> VfsResult<VfsNodeRef> {
        match name {
            "" | "." => {
                let me = self.this.upgrade().ok_or(VfsError::NotFound)?;
                Ok(me)
            }
            ".." => self.parent().ok_or(VfsError::NotFound),
            _ => self
                .children
                .read()
                .get(name)
                .cloned()
                .ok_or(VfsError::NotFound),
        }
    }

    /// Walk a list of directory segments down from this node, rejecting any
    /// segment that resolves to something other than a directory.
    fn walk_dir(&self, dirs: &[&str]) -> VfsResult<VfsNodeRef> {
        let mut node = self
            .this
            .upgrade()
            .map(|me| me as VfsNodeRef)
            .ok_or(VfsError::NotFound)?;
        for seg in dirs {
            let next = {
                let dir = node
                    .as_any()
                    .downcast_ref::<DirNode>()
                    .ok_or(VfsError::InvalidInput)?;
                dir.sub_dir(seg)?
            };
            node = next;
        }
        Ok(node)
    }
}

impl VfsNodeOps for DirNode {
    fn get_attr(&self) -> VfsResult<VfsNodeAttr> {
        Ok(VfsNodeAttr::new_dir(4096, 0))
    }

    fn parent(&self) -> Option<VfsNodeRef> {
        self.parent.read().upgrade()
    }

    fn lookup(self: Arc<Self>, path: &str) -> VfsResult<VfsNodeRef> {
        let (name, rest) = split_path(path);
        let node = match name {
            "" | "." => Ok(self.clone() as VfsNodeRef),
            ".." => self.parent().ok_or(VfsError::NotFound),
            _ => self
                .children
                .read()
                .get(name)
                .cloned()
                .ok_or(VfsError::NotFound),
        }?;

        if let Some(rest) = rest {
            node.lookup(rest)
        } else {
            Ok(node)
        }
    }

    fn read_dir(&self, start_idx: usize, dirents: &mut [VfsDirEntry]) -> VfsResult<usize> {
        let children = self.children.read();
        let mut children = children.iter().skip(start_idx.max(2) - 2);
        for (i, ent) in dirents.iter_mut().enumerate() {
            match i + start_idx {
                0 => *ent = VfsDirEntry::new(".", VfsNodeType::Dir),
                1 => *ent = VfsDirEntry::new("..", VfsNodeType::Dir),
                _ => {
                    if let Some((name, node)) = children.next() {
                        *ent = VfsDirEntry::new(name, node.get_attr().unwrap().file_type());
                    } else {
                        return Ok(i);
                    }
                }
            }
        }
        Ok(dirents.len())
    }

    fn create(&self, path: &str, ty: VfsNodeType) -> VfsResult {
        log::debug!("create {:?} at ramfs: {}", ty, path);
        let (name, rest) = split_path(path);
        if let Some(rest) = rest {
            match name {
                "" | "." => self.create(rest, ty),
                ".." => self.parent().ok_or(VfsError::NotFound)?.create(rest, ty),
                _ => {
                    let subdir = self
                        .children
                        .read()
                        .get(name)
                        .ok_or(VfsError::NotFound)?
                        .clone();
                    subdir.create(rest, ty)
                }
            }
        } else if name.is_empty() || name == "." || name == ".." {
            Ok(()) // already exists
        } else {
            self.create_node(name, ty)
        }
    }

    fn remove(&self, path: &str) -> VfsResult {
        log::debug!("remove at ramfs: {}", path);
        let (name, rest) = split_path(path);
        if let Some(rest) = rest {
            match name {
                "" | "." => self.remove(rest),
                ".." => self.parent().ok_or(VfsError::NotFound)?.remove(rest),
                _ => {
                    let subdir = self
                        .children
                        .read()
                        .get(name)
                        .ok_or(VfsError::NotFound)?
                        .clone();
                    subdir.remove(rest)
                }
            }
        } else if name.is_empty() || name == "." || name == ".." {
            Err(VfsError::InvalidInput) // remove '.' or '..
        } else {
            self.remove_node(name)
        }
    }

    /// Rename an entry of this RAM filesystem.
    ///
    /// 难点不在换键，而在**两个入参不在同一坐标系**：`axfs` 的
    /// `RootDirectory::rename` 只给 src 剥掉挂载前缀，dst 是原样转发的
    /// （`modules/axfs/src/root.rs` 里那句 `fs.root_dir().rename(rest_path, dst_path)`），
    /// 于是 `/tmp/f1 -> /tmp/f2` 到本 fs 时是 `"/f1"` 与 `"/tmp/f2"` —— dst 多出来的
    /// 那一段是挂载点，在本 fs 里根本查不到。
    ///
    /// 这里按**段数差**剥掉 dst 的头部（差值恰好等于挂载前缀的段数），再要求两边的父目录
    /// 段逐段相等：相等就是同目录换名，不等就是调用方要的跨目录 move，按题意
    /// （"Only support rename, NOT move"）拒绝。之所以不直接取 basename：那样
    /// `/tmp/a/x -> /tmp/b/y` 会被当成同级改名悄悄做掉，是错的，只是本题的用例看不见。
    fn rename(&self, src_path: &str, dst_path: &str) -> VfsResult {
        log::debug!("rename {} -> {} at ramfs", src_path, dst_path);
        let src = components(src_path);
        let dst = components(dst_path);
        let (&src_name, src_dirs) = src.split_last().ok_or(VfsError::InvalidInput)?;
        let (&dst_name, dst_dirs) = dst.split_last().ok_or(VfsError::InvalidInput)?;
        if src_name == ".." {
            return Err(VfsError::InvalidInput); // 目录自身不可改名
        }
        let skip = dst.len().saturating_sub(src.len());
        if dst_dirs.get(skip..).unwrap_or(&[]) != src_dirs {
            return Err(VfsError::InvalidInput); // move, not rename
        }
        let parent = self.walk_dir(src_dirs)?;
        let parent = parent
            .as_any()
            .downcast_ref::<DirNode>()
            .ok_or(VfsError::InvalidInput)?;
        parent.rename_here(src_name, dst_name)
    }

    axfs_vfs::impl_vfs_dir_default! {}
}

/// Path segments, with empty ones and `.` dropped so that a leading `/` or an
/// in-path `.` never skews the depth arithmetic used by [`DirNode::rename`].
fn components(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect()
}

fn split_path(path: &str) -> (&str, Option<&str>) {
    let trimmed_path = path.trim_start_matches('/');
    trimmed_path.find('/').map_or((trimmed_path, None), |n| {
        (&trimmed_path[..n], Some(&trimmed_path[n + 1..]))
    })
}
