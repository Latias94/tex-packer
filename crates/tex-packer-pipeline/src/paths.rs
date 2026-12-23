//! Single-source cross-platform path normalization, containment, and rebasing utilities.
//!
//! Centralizes filesystem path identity across discovery, manifest rebasing, overwrite
//! protection, caching, unpacking, CLI watching, and GUI project handling:
//!
//! - Resolves existing ancestors via [`std::fs::canonicalize`] so real symlink semantics apply.
//! - Lexically normalizes `.` and `..` across nonexistent path tails (preventing aliases such
//!   as `new/../sprites` from bypassing input-overwrite protection before directories exist).
//! - Strips Windows verbatim `\\?\` prefixes cleanly for portable rebasing and display while
//!   using ASCII case-insensitive comparison keys on Windows.

use std::path::{Component, Path, PathBuf};

/// Strongly typed canonical path comparison key (prevents accidentally mixing filesystem
/// identity keys with logical sprite keys or raw display strings).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct PathKey(String);

impl PathKey {
    /// Builds a canonical comparison key for `path`.
    #[inline]
    pub(crate) fn new(path: &Path) -> Self {
        Self(normalize_path_key(path))
    }
}

/// Resolves `path` against `base_dir` when relative, preserving absolute paths verbatim.
pub(crate) fn resolve_path(base_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

/// Canonicalizes `path` cleanly across both existing and nonexistent path segments, resolving
/// symlinks on existing ancestors, collapsing `.` and `..` across nonexistent tails, and
/// stripping Windows `\\?\` verbatim prefixes so paths remain portable and comparable.
pub fn canonicalize_clean(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };

    if let Ok(canon) = std::fs::canonicalize(&abs) {
        return strip_windows_verbatim(canon);
    }

    // Walk components left-to-right so existing symlinked ancestors canonicalize BEFORE
    // any subsequent `..`, while nonexistent intermediate segments (`new/../sprites`)
    // collapse lexically instead of stalling ancestor traversal.
    let mut resolved = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;

    for comp in abs.components() {
        match comp {
            Component::Prefix(prefix) => {
                resolved.push(strip_prefix_verbatim(prefix.as_os_str()));
            }
            Component::RootDir => {
                resolved.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::Normal(seg) => {
                resolved.push(seg);
                normal_depth += 1;
                if resolved.exists()
                    && let Ok(canon) = std::fs::canonicalize(&resolved)
                {
                    resolved = strip_windows_verbatim(canon);
                    normal_depth = count_normal_components(&resolved);
                }
            }
            Component::ParentDir => {
                if resolved.exists()
                    && let Ok(canon) = std::fs::canonicalize(&resolved)
                {
                    resolved = strip_windows_verbatim(canon);
                    normal_depth = count_normal_components(&resolved);
                }
                if normal_depth > 0 {
                    resolved.pop();
                    normal_depth -= 1;
                } else if !has_root {
                    resolved.push(Component::ParentDir);
                }
            }
        }
    }

    if resolved.exists()
        && let Ok(canon) = std::fs::canonicalize(&resolved)
    {
        return strip_windows_verbatim(canon);
    }
    strip_windows_verbatim(resolved)
}

/// Produces a normalized, canonicalized path comparison key (handling Windows case-insensitivity,
/// verbatim `\\?\` prefixes, and nonexistent intermediate segments including `..`).
pub fn normalize_path_key(path: &Path) -> String {
    let resolved = canonicalize_clean(path);
    let mut s = resolved.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_string();
    }
    while s.len() > 1 && s.ends_with('/') {
        // Keep drive roots like `c:/` cleanly normalized without stripping the colon.
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    #[cfg(windows)]
    {
        s.make_ascii_lowercase();
    }
    s
}

/// Returns `true` when `path` equals `dir` or resides strictly underneath `dir`, using
/// [`normalize_path_key`] so Windows `\\?\` verbatim prefixes, case differences, and
/// nonexistent/deleted leaf files compare accurately without sibling-prefix false positives.
///
/// ```
/// use std::path::Path;
/// use tex_packer_pipeline::path_is_within;
///
/// let pages = Path::new("atlas-out");
/// assert!(path_is_within(pages, pages));
/// assert!(path_is_within(&pages.join("ui_0.png"), pages));
/// assert!(!path_is_within(Path::new("atlas-output-old"), pages));
/// ```
pub fn path_is_within(path: &Path, dir: &Path) -> bool {
    let p = normalize_path_key(path);
    let d = normalize_path_key(dir);
    if p == d {
        return true;
    }
    if d.ends_with('/') {
        return p.starts_with(&d);
    }
    p.starts_with(&d) && p.as_bytes().get(d.len()) == Some(&b'/')
}

/// Computes a relative path from `base` to `target` after canonicalizing both sides cleanly.
/// Returns `None` when `target` and `base` lie on different roots/drives.
pub(crate) fn relative_path_from(target: &Path, base: &Path) -> Option<PathBuf> {
    let t_clean = canonicalize_clean(target);
    let b_clean = canonicalize_clean(base);
    let t_comps: Vec<Component<'_>> = t_clean.components().collect();
    let b_comps: Vec<Component<'_>> = b_clean.components().collect();

    if !same_root_prefix(t_comps.first(), b_comps.first()) {
        return None;
    }

    let mut common = 0usize;
    while common < t_comps.len()
        && common < b_comps.len()
        && components_equal(&t_comps[common], &b_comps[common])
    {
        common += 1;
    }

    let mut rel = PathBuf::new();
    for _ in common..b_comps.len() {
        rel.push("..");
    }
    for comp in &t_comps[common..] {
        rel.push(comp.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    Some(rel)
}

/// Normalizes `path` relative to `root` using forward slashes.
pub(crate) fn normalize_rel_path(root: &Path, path: &Path) -> String {
    let rel = if root.is_file() {
        path.file_name().map(Path::new).unwrap_or(path)
    } else {
        path.strip_prefix(root).unwrap_or(path)
    };
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Returns the nearest existing ancestor directory for `path` (used by `watch` when a
/// configured source root has not been created yet).
pub fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = canonicalize_clean(path);
    loop {
        if cur.exists() {
            return Some(if cur.is_file() {
                cur.parent().unwrap_or(&cur).to_path_buf()
            } else {
                cur
            });
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn count_normal_components(path: &Path) -> usize {
    path.components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count()
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let bytes = rest.as_bytes();
                if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

fn strip_prefix_verbatim(prefix: &std::ffi::OsStr) -> PathBuf {
    strip_windows_verbatim(PathBuf::from(prefix))
}

fn same_root_prefix(a: Option<&Component<'_>>, b: Option<&Component<'_>>) -> bool {
    match (a, b) {
        (Some(ca), Some(cb)) => components_equal(ca, cb),
        (None, None) => true,
        _ => false,
    }
}

fn components_equal(a: &Component<'_>, b: &Component<'_>) -> bool {
    #[cfg(windows)]
    {
        if let (Some(sa), Some(sb)) = (a.as_os_str().to_str(), b.as_os_str().to_str()) {
            return sa.eq_ignore_ascii_case(sb);
        }
    }
    a == b
}
