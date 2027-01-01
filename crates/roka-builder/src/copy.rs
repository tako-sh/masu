mod prefetch;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::chmod::Chmod;
use crate::dockerignore::{DockerIgnore, component_match};
use crate::layer::{self, LinkTracker};
use crate::tarwrite::TarWriter;
use crate::unpack::IdMap2;
use crate::{BuildError, Result};

pub struct CopyMode<'a> {
    /// Create the destination independently of any parent filesystem.
    pub linked: bool,
    /// Force an owner for every copied entry (--chown).
    pub owner: Option<(u64, u64)>,
    /// Apply a file mode to each source entry (--chmod).
    pub mode: Option<&'a Chmod>,
    /// A symbolic mode applies to copied entries inside the destination,
    /// leaving the destination directory itself at its existing/default mode.
    pub directory_mode: Option<(&'a str, u32)>,
    /// Matched source suffix after the --parents pivot.
    pub parents: Option<&'a str>,
    /// Preserve source ownership for COPY --from when IDs can be mapped.
    pub preserve_owner: bool,
    /// Context-relative ignore rules, including named contexts.
    pub ignore: Option<&'a DockerIgnore>,
    /// --exclude patterns and the logical root of this source tree.
    pub exclude: Option<(&'a DockerIgnore, &'a str)>,
}

impl CopyMode<'_> {
    fn has_includes(&self) -> bool {
        self.ignore.is_some_and(DockerIgnore::has_includes)
            || self.exclude.is_some_and(|(rules, _)| rules.has_includes())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedSource {
    pub path: String,
    /// Logical source path for ignore-rule matching and destination naming.
    pub logical: String,
    /// Logical filename of the source when final symlinks are resolved.
    pub name: Option<String>,
}

/// Matches within one pattern are sorted and deduplicated by expand_one_pattern.
/// Keep separate arguments in instruction order, including repeated matches.
pub fn expand_source(root: &Path, raw: &str, follow_final: bool) -> Result<Vec<ExpandedSource>> {
    expand_one_pattern(root, raw)?
        .into_iter()
        .map(|(path, logical)| {
            let name = if follow_final && !logical.is_empty() {
                Some(filename_of(&logical)?.to_string())
            } else {
                None
            };
            let path = if follow_final {
                resolve_path_below(root, &path, true, false)?.unwrap_or(path)
            } else {
                path
            };
            Ok(ExpandedSource {
                path,
                logical,
                name,
            })
        })
        .collect()
}

/// COPY --parents retains the matched logical path, including symlink
/// aliases. A /./ pivot discards the prefix used to locate the source.
pub fn preserved_path(raw: &str, logical: &str) -> Result<String> {
    let Some((prefix, _)) = raw.split_once("/./") else {
        return Ok(logical.to_owned());
    };
    let mut remaining = logical;
    for part in prefix.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if part == "**" {
            return Err(BuildError::new(
                "recursive wildcard before COPY --parents pivot",
            ));
        }
        remaining = remaining.split_once('/').map_or("", |(_, rest)| rest);
    }
    Ok(remaining.to_owned())
}

fn child_path(parent: &str, child: &str) -> String {
    if parent.is_empty() {
        return child.to_string();
    }
    let mut path = String::with_capacity(parent.len() + 1 + child.len());
    path.push_str(parent);
    path.push('/');
    path.push_str(child);
    path
}

/// Resolve symlinks in a path relative to an image/context root. Symlink
/// targets are interpreted inside that root; absolute targets restart at the
/// root and parent components never escape above it.
pub fn resolve_path_below(
    root: &Path,
    relative: &str,
    follow_final: bool,
    allow_missing: bool,
) -> Result<Option<String>> {
    use std::collections::VecDeque;
    let mut resolved: Vec<String> = Vec::new();
    let mut queue: VecDeque<String> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    let mut links = 0usize;
    while let Some(part) = queue.pop_front() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                resolved.pop();
                continue;
            }
            _ => {}
        }
        if part.contains('\0') {
            return Err(BuildError::new("path contains NUL"));
        }
        let is_final = queue.is_empty();
        let mut candidate_parts = resolved.clone();
        candidate_parts.push(part.clone());
        let candidate = candidate_parts.join("/");
        let full = root.join(&candidate);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() && (!is_final || follow_final) => {
                links += 1;
                if links > 40 {
                    return Err(BuildError::new(format!(
                        "too many symlinks resolving /{relative}"
                    )));
                }
                let target = fs::read_link(&full)
                    .map_err(|e| BuildError::new(format!("read link /{candidate}: {e}")))?;
                let target = target.to_str().ok_or_else(|| {
                    BuildError::new(format!("symlink /{candidate} target is not UTF-8"))
                })?;
                if target.starts_with('/') {
                    resolved.clear();
                }
                let target_parts: Vec<String> = target
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
                    .collect();
                for target_part in target_parts.into_iter().rev() {
                    queue.push_front(target_part);
                }
            }
            Ok(meta) => {
                resolved.push(part);
                if !is_final && !meta.is_dir() {
                    return Err(BuildError::new(format!(
                        "path /{relative} traverses non-directory /{candidate}"
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !allow_missing {
                    return Ok(None);
                }
                resolved.push(part);
                while let Some(remaining) = queue.pop_front() {
                    match remaining.as_str() {
                        "" | "." => {}
                        ".." => {
                            resolved.pop();
                        }
                        _ => resolved.push(remaining),
                    }
                }
                return Ok(Some(resolved.join("/")));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(resolved.join("/")))
}

// All COPY paths and patterns use UTF-8. A partial tree must never be
// mistaken for a successful build or a cache hit.
fn sorted_names(dir: &Path) -> Result<impl Iterator<Item = String>> {
    Ok(sorted_entries(dir, false)?
        .into_iter()
        .map(|(name, _)| name))
}

fn sorted_entries(dir: &Path, classify: bool) -> Result<Vec<(String, bool)>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().into_string().map_err(|_| {
            BuildError::new(format!("COPY source name is not UTF-8: {:?}", entry.path()))
        })?;
        let regular = classify && entry.file_type().is_ok_and(|kind| kind.is_file());
        names.push((name, regular));
    }
    names.sort_unstable();
    Ok(names)
}

fn expand_one_pattern(root: &Path, raw: &str) -> Result<Vec<(String, String)>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(BuildError::new("COPY source cannot be empty"));
    }
    let cleaned = raw.trim_start_matches('/');
    if cleaned.split('/').any(|p| p == "..") {
        return Err(BuildError::new(format!(
            "COPY source '{raw}' cannot contain '..'"
        )));
    }
    let parts: Vec<&str> = cleaned
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() {
        return Ok(vec![(String::new(), String::new())]);
    }
    let mut current = vec![(String::new(), String::new())];
    for (index, part) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        if *part == ".." {
            return Err(BuildError::new(format!("invalid COPY source '{raw}'")));
        }
        let mut next = Vec::new();
        if *part == "**" {
            for (dir, dir_logical) in &current {
                let mut found = Vec::new();
                if last {
                    collect_all(root, dir, &mut found, 0)?;
                } else {
                    collect_dirs_including_root(root, dir, &mut found, 0)?;
                }
                for found_path in found {
                    // The walk includes its starting directory when ** matches
                    // zero components. Its logical prefix is already complete.
                    let suffix = found_path[dir.len()..].trim_start_matches('/');
                    let logical = if suffix.is_empty() {
                        dir_logical.clone()
                    } else {
                        child_path(dir_logical, suffix)
                    };
                    next.push((found_path, logical));
                }
            }
            next.sort();
            next.dedup();
            current = next;
            continue;
        }
        let wildcard = part.bytes().any(|b| matches!(b, b'*' | b'?' | b'['));
        for (dir, dir_logical) in &current {
            let dir_path = if dir.is_empty() {
                root.to_path_buf()
            } else {
                root.join(dir)
            };
            if wildcard {
                let meta = match fs::symlink_metadata(&dir_path) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(BuildError::new(format!(
                            "inspect '{}': {e}",
                            dir_path.display()
                        )));
                    }
                };
                if !meta.is_dir() {
                    continue;
                }
                for name in sorted_names(&dir_path)? {
                    if !component_match(part, &name) {
                        continue;
                    }
                    let child = if dir.is_empty() {
                        name.clone()
                    } else {
                        format!("{dir}/{name}")
                    };
                    let child_logical = child_path(dir_logical, &name);
                    if !last {
                        let Some(resolved) = resolve_path_below(root, &child, true, false)? else {
                            continue;
                        };
                        if !root.join(&resolved).is_dir() {
                            continue;
                        }
                        next.push((resolved, child_logical));
                    } else {
                        next.push((child, child_logical));
                    }
                }
            } else {
                let child = if dir.is_empty() {
                    (*part).to_string()
                } else {
                    format!("{dir}/{part}")
                };
                let child_logical = child_path(dir_logical, part);
                if let Some(resolved) = resolve_path_below(root, &child, !last, false)? {
                    if !last && !root.join(&resolved).is_dir() {
                        continue;
                    }
                    next.push((resolved, child_logical));
                }
            }
        }
        next.sort();
        next.dedup();
        current = next;
        if current.is_empty() {
            break;
        }
    }
    if current.is_empty() {
        return Err(BuildError::new(format!(
            "COPY source '{raw}' matched no files"
        )));
    }
    Ok(current)
}

fn collect_all(root: &Path, rel: &str, out: &mut Vec<String>, depth: u32) -> Result<()> {
    if depth > 64 {
        return Err(BuildError::new("COPY source tree is too deep"));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() {
        out.push(rel.to_string());
        return Ok(());
    }
    for name in sorted_names(&dir)? {
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let meta = fs::symlink_metadata(root.join(&child))?;
        out.push(child.clone());
        if meta.is_dir() {
            collect_all(root, &child, out, depth + 1)?;
        }
    }
    Ok(())
}

fn collect_dirs_including_root(
    root: &Path,
    rel: &str,
    out: &mut Vec<String>,
    depth: u32,
) -> Result<()> {
    if depth > 64 {
        return Err(BuildError::new("COPY source tree is too deep"));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => out.push(rel.to_string()),
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    for name in sorted_names(&dir)? {
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let meta = fs::symlink_metadata(root.join(&child))?;
        if meta.is_dir() {
            collect_dirs_including_root(root, &child, out, depth + 1)?;
        }
    }
    Ok(())
}

// A linked COPY must replace any lower-layer symlink along the destination
// with a directory. Emit the parents before their children, once per layer.
pub(crate) fn emit_link_parents(
    writer: &mut TarWriter<impl std::io::Write>,
    dest: &str,
    owner: Option<(u64, u64)>,
    mode: u32,
    seen: &mut Option<BTreeMap<String, bool>>,
) -> Result<()> {
    layer::validate_dest_path(dest)?;
    let (uid, gid) = owner.unwrap_or_default();
    for (end, _) in dest.match_indices('/') {
        let parent = &dest[..end];
        if let Some(paths) = seen {
            if paths.contains_key(parent) {
                continue;
            }
            paths.insert(parent.to_owned(), true);
        }
        writer.add_empty(&crate::tarwrite::Entry {
            path: parent.to_owned(),
            kind: crate::tarwrite::EntryKind::Directory,
            mode,
            uid,
            gid,
            ..Default::default()
        })?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn emit_source(
    writer: &mut TarWriter<impl std::io::Write>,
    links: &mut LinkTracker,
    root: &Path,
    rel: &str,
    logical_rel: &str,
    dest: &str,
    mode: &CopyMode<'_>,
    ids: IdMap2,
    emitted: &mut usize,
    seen: &mut Option<BTreeMap<String, bool>>,
) -> Result<()> {
    // Only the Mac guest mounts the read-only project share here. Merged
    // sources and sparse linked copies need the serial destination map.
    let parallel = cfg!(target_os = "linux")
        && seen.is_none()
        && !mode.preserve_owner
        && mode.ignore.is_some()
        && root.starts_with("/mnt/roka")
        && Path::new("/etc/roka/macos-guest").is_file();
    let mut tree = Tree {
        writer,
        links,
        root,
        mode,
        ids,
        emitted,
        seen,
    };
    tree.run(rel, logical_rel, dest, parallel)
}

struct Tree<'a, W: std::io::Write> {
    writer: &'a mut TarWriter<W>,
    links: &'a mut LinkTracker,
    root: &'a Path,
    mode: &'a CopyMode<'a>,
    ids: IdMap2,
    emitted: &'a mut usize,
    seen: &'a mut Option<BTreeMap<String, bool>>,
}

impl<W: std::io::Write> Tree<'_, W> {
    fn run(&mut self, rel: &str, logical_rel: &str, dest: &str, parallel: bool) -> Result<()> {
        if !parallel {
            return self.emit(rel, logical_rel, dest, 0, false, None);
        }
        std::thread::scope(|scope| {
            let mut readers = prefetch::Readers::new(scope);
            let result = self.emit(rel, logical_rel, dest, 0, false, Some(&mut readers));
            // An earlier read error takes precedence over a later walk error.
            readers.finish(self)?;
            result
        })
    }

    fn append(&mut self, source: &Path, meta: &fs::Metadata, dest: &str) -> Result<()> {
        let owner = match self.mode.owner {
            Some(owner) => owner,
            None if self.mode.preserve_owner && self.ids.uids > 1 && self.ids.gids > 1 => {
                (u64::from(meta.uid()), u64::from(meta.gid()))
            }
            None => (0, 0),
        };
        let mode = match self.mode.directory_mode {
            Some((root, bits)) if meta.is_dir() && dest == root => Some(bits),
            _ => self.mode.mode.map(|m| m.apply(meta.mode(), meta.is_dir())),
        };
        layer::append_fs_entry(self.writer, source, meta, dest, owner, mode, self.links)
    }

    // Preserve directory permissions along each selected path. Resolve
    // aliases inside the source root, while retaining their logical names.
    // Select only the ancestors themselves, never their other children.
    fn emit_parents(&mut self, logical: &str, dest: &str, suffix: &str) -> Result<bool> {
        let src_root = logical.strip_suffix(suffix).expect("logical source suffix");
        let dst_root = dest.strip_suffix(suffix).expect("destination suffix");
        if self.mode.linked {
            let first = suffix.split('/').next().unwrap_or_default();
            let mode = match self.mode.mode {
                Some(Chmod::Octal(bits)) => *bits,
                _ => 0o755,
            };
            emit_link_parents(
                self.writer,
                &dest[..dst_root.len() + first.len()],
                self.mode.owner,
                mode,
                self.seen,
            )?;
        }
        for (end, _) in suffix.match_indices('/') {
            let parent = &dest[..dst_root.len() + end];
            if let Some(&directory) = self.seen.as_ref().and_then(|paths| paths.get(parent)) {
                if !directory {
                    return Ok(false);
                }
                continue;
            }
            let rel = &logical[..src_root.len() + end];
            let path = resolve_path_below(self.root, rel, true, false)?
                .ok_or_else(|| BuildError::new("COPY parent disappeared"))?;
            let path = self.root.join(path);
            let meta = fs::symlink_metadata(&path)?;
            if !meta.is_dir() {
                return Err(BuildError::new("COPY parent must be a directory"));
            }
            self.append(&path, &meta, parent)?;
            if let Some(paths) = self.seen {
                paths.insert(parent.to_owned(), true);
            }
        }
        Ok(true)
    }

    fn emit(
        &mut self,
        rel: &str,
        logical_rel: &str,
        dest: &str,
        depth: u32,
        regular: bool,
        mut readers: Option<&mut prefetch::Readers<'_, '_>>,
    ) -> Result<()> {
        let mode = self.mode;
        let root = self.root;
        if depth > 256 {
            return Err(BuildError::new("COPY source tree is too deep"));
        }
        let source = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let ignore_rel = if logical_rel.is_empty() {
            rel
        } else {
            logical_rel
        };
        // .dockerignore applies to the whole context. --exclude starts at
        // each source directory and cannot bring back ignored context files.
        let ignored = mode
            .ignore
            .filter(|rules| rules.excluded(Path::new(ignore_rel)));
        let filtered = if let Some((rules, root)) = mode.exclude {
            let relative = ignore_rel
                .strip_prefix(root)
                .ok_or_else(|| BuildError::new("COPY path is outside its --exclude root"))?;
            rules.excluded(Path::new(relative)).then_some(rules)
        } else {
            None
        };
        // A negation can bring back children only within its own rule set.
        if ignored.is_some_and(|rules| !rules.has_includes())
            || filtered.is_some_and(|rules| !rules.has_includes())
        {
            return Ok(());
        }
        let excluded = ignored.is_some() || filtered.is_some();
        if regular && let Some(pool) = readers.as_deref_mut() {
            if !excluded {
                pool.push(self, source, dest, None)?;
                *self.emitted += 1;
            }
            return Ok(());
        }
        let meta = match fs::symlink_metadata(&source) {
            Ok(meta) => meta,
            Err(_) if excluded => return Ok(()),
            Err(e) => return Err(BuildError::new(format!("inspect COPY source /{rel}: {e}"))),
        };
        if !excluded && dest.is_empty() && !meta.is_dir() {
            return Err(BuildError::new(
                "a file cannot be copied to the image root directly",
            ));
        }
        let is_dir = meta.is_dir();
        if !excluded && !dest.is_empty() {
            match self
                .seen
                .as_ref()
                .and_then(|paths| paths.get(dest))
                .copied()
            {
                Some(false) => {
                    // A later source owns this path with a non-directory. Do not
                    // emit this entry or descend into an overwritten directory.
                    return Ok(());
                }
                Some(true) => {
                    // A later directory already owns the metadata for this path;
                    // keep merging files from this earlier directory below it.
                }
                None => {
                    // An include rule can bring back a child without its parent.
                    if depth == 0
                        && let Some(suffix) = mode.parents
                    {
                        if !self.emit_parents(logical_rel, dest, suffix)? {
                            return Ok(());
                        }
                    } else if mode.linked && (depth == 0 || mode.has_includes()) {
                        emit_link_parents(self.writer, dest, mode.owner, 0o755, self.seen)?;
                    }
                    if let Some(pool) = readers.as_deref_mut() {
                        pool.push(self, source.clone(), dest, Some(meta))?;
                    } else {
                        self.append(&source, &meta, dest)?;
                    }
                    *self.emitted += 1;
                    if let Some(paths) = self.seen {
                        paths.insert(dest.to_string(), is_dir);
                    }
                }
            }
        }
        if is_dir {
            let alias = ignore_rel != rel;
            // Only a regular-file hint allows deferring inspection. Directories
            // still need an ordered walk for pruning and include rules.
            let entries = sorted_entries(&source, readers.is_some())?;
            for (name, regular) in entries {
                let child_rel = child_path(rel, &name);
                let child_dest = join_dest(dest, &name)?;
                let logical = alias.then(|| child_path(ignore_rel, &name));
                let child_logical = logical.as_deref().unwrap_or(&child_rel);
                self.emit(
                    &child_rel,
                    child_logical,
                    &child_dest,
                    depth + 1,
                    regular,
                    readers.as_deref_mut(),
                )?;
            }
        }
        Ok(())
    }
}

pub fn join_dest(parent: &str, child: &str) -> Result<String> {
    let parent = parent.trim_start_matches('/').trim_end_matches('/');
    let child = child.trim_start_matches('/');
    if child.is_empty()
        || child
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(BuildError::new(format!(
            "invalid image destination path '{child}'"
        )));
    }
    Ok(child_path(parent, child))
}

pub fn filename_of(rel: &str) -> Result<&str> {
    if rel.is_empty() {
        return Err(BuildError::new("COPY root directory has no filename"));
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    if name.is_empty() || name == "." || name == ".." {
        return Err(BuildError::new(format!("invalid COPY source path '{rel}'")));
    }
    Ok(name)
}

pub fn validate_image_dest(dest: &str) -> Result<String> {
    let mut out = Vec::new();
    for part in dest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.pop().is_none() {
                    return Err(BuildError::new(format!(
                        "destination path '{dest}' escapes the image root"
                    )));
                }
            }
            other => {
                if other.starts_with(".wh.") {
                    return Err(BuildError::new(format!(
                        "destination path component '{other}' is reserved"
                    )));
                }
                out.push(other);
            }
        }
    }
    Ok(out.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_globs_in_stable_order_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        fs::write(dir.path().join("src/a.rs"), b"a").unwrap();
        fs::write(dir.path().join("src/nested/b.rs"), b"b").unwrap();
        fs::write(dir.path().join("other.txt"), b"c").unwrap();
        let expand = |pattern| {
            expand_source(dir.path(), pattern, false)
                .map(|sources| sources.into_iter().map(|s| s.path).collect::<Vec<_>>())
        };
        assert_eq!(expand("src/*.rs").unwrap(), vec!["src/a.rs"]);
        assert_eq!(
            expand("**/*.rs").unwrap(),
            vec!["src/a.rs", "src/nested/b.rs"]
        );
        assert!(expand("../escape").is_err());
        assert!(expand("missing").is_err());
        assert_eq!(expand(".").unwrap(), vec![String::new()]);
    }

    #[test]
    fn recursive_glob_preserves_the_logical_prefix_at_every_depth() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir_all(dir.path().join("src/nested"))?;
        fs::write(dir.path().join("src/a.rs"), b"a")?;
        fs::write(dir.path().join("src/nested/b.rs"), b"b")?;
        std::os::unix::fs::symlink("src", dir.path().join("alias"))?;
        let matches = expand_source(dir.path(), "alias/**/*.rs", false)?;
        let paths: Vec<_> = matches
            .iter()
            .map(|s| (s.path.as_str(), s.logical.as_str()))
            .collect();
        assert_eq!(
            paths,
            [
                ("src/a.rs", "alias/a.rs"),
                ("src/nested/b.rs", "alias/nested/b.rs")
            ]
        );
        Ok(())
    }

    #[test]
    fn validates_destination_paths() {
        assert_eq!(validate_image_dest("app/../etc/./x").unwrap(), "etc/x");
        assert!(validate_image_dest("../../escape").is_err());
        assert!(validate_image_dest("app/.wh.evil").is_err());
        assert_eq!(join_dest("app", "index.js").unwrap(), "app/index.js");
    }
}
