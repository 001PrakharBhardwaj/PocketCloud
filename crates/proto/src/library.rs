//! Folders and paths: how the unified library is organised.
//!
//! Folders are virtual. They group files in the library no matter which device
//! physically stores each file, so moving a file between folders never moves bytes.

use crate::FileInfo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The id used for the top level of the library.
pub const ROOT_FOLDER: &str = "";
/// Longest allowed file or folder name, in bytes.
pub const MAX_NAME_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderInfo {
    pub id: String,
    /// [`ROOT_FOLDER`] for top-level folders.
    pub parent_id: String,
    pub name: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateFolderRequest {
    #[serde(default)]
    pub parent_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateFolderRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// Check a file or folder name. Returns a message for the user if it is not allowed.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("a name can't be empty".into());
    }
    if name.trim() != name {
        return Err(format!("'{name}' starts or ends with a space"));
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(format!("names can be at most {MAX_NAME_BYTES} bytes long"));
    }
    if name == "." || name == ".." {
        return Err(format!("'{name}' is not allowed as a name"));
    }
    if name.contains(['/', '\\']) {
        return Err(format!("'{name}' contains a slash, which names can't have"));
    }
    if name.chars().any(char::is_control) {
        return Err("names can't contain control characters".into());
    }
    Ok(())
}

/// Split a library path like `Photos/2026/beach.jpg` into its names.
/// A leading or trailing slash is ignored; `""` and `"/"` mean the top level.
pub fn split_path(path: &str) -> Result<Vec<&str>, String> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    for part in &parts {
        if part.is_empty() {
            return Err(format!("'{path}' has an empty part (two slashes in a row)"));
        }
        validate_name(part)?;
    }
    Ok(parts)
}

/// What a path points to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry<'a> {
    Root,
    Folder(&'a FolderInfo),
    File(&'a FileInfo),
}

/// The whole library of one account: every folder and every file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Library {
    pub folders: Vec<FolderInfo>,
    pub files: Vec<FileInfo>,
}

impl Library {
    pub fn folder(&self, id: &str) -> Option<&FolderInfo> {
        self.folders.iter().find(|f| f.id == id)
    }

    /// Full path of a folder, like `Photos/2026`. The top level is `""`.
    pub fn folder_path(&self, id: &str) -> String {
        let mut parts = Vec::new();
        let mut current = id;
        // Bounded by the folder count, so a damaged tree can't loop forever.
        for _ in 0..=self.folders.len() {
            match self.folder(current) {
                Some(f) => {
                    parts.push(f.name.as_str());
                    current = &f.parent_id;
                }
                None => break,
            }
        }
        parts.reverse();
        parts.join("/")
    }

    /// Full path of a file, like `Photos/2026/beach.jpg`.
    pub fn file_path(&self, file: &FileInfo) -> String {
        join_path(&self.folder_path(&file.folder_id), &file.name)
    }

    /// Folders directly inside `parent_id`, sorted by name.
    pub fn subfolders(&self, parent_id: &str) -> Vec<&FolderInfo> {
        let mut v: Vec<&FolderInfo> = self.folders.iter().filter(|f| f.parent_id == parent_id).collect();
        v.sort_by_key(|f| sort_key(&f.name));
        v
    }

    /// Files directly inside `folder_id`, sorted by name.
    pub fn files_in(&self, folder_id: &str) -> Vec<&FileInfo> {
        let mut v: Vec<&FileInfo> = self.files.iter().filter(|f| f.folder_id == folder_id).collect();
        v.sort_by_key(|f| sort_key(&f.name));
        v
    }

    /// Every folder id inside `folder_id`, at any depth, including itself.
    pub fn folder_and_descendants(&self, folder_id: &str) -> Vec<String> {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for f in &self.folders {
            children.entry(f.parent_id.as_str()).or_default().push(&f.id);
        }
        let mut out = vec![folder_id.to_string()];
        let mut i = 0;
        while i < out.len() && out.len() <= self.folders.len() + 1 {
            if let Some(kids) = children.get(out[i].as_str()) {
                out.extend(kids.iter().map(|k| k.to_string()));
            }
            i += 1;
        }
        out
    }

    /// Every file inside `folder_id` at any depth, sorted by path.
    pub fn files_under(&self, folder_id: &str) -> Vec<&FileInfo> {
        let ids = self.folder_and_descendants(folder_id);
        let mut v: Vec<(String, &FileInfo)> = self
            .files
            .iter()
            .filter(|f| ids.contains(&f.folder_id))
            .map(|f| (self.file_path(f), f))
            .collect();
        v.sort_by_key(|(p, _)| sort_key(p));
        v.into_iter().map(|(_, f)| f).collect()
    }

    /// Find what a path points to. Names match exactly (case-sensitive).
    pub fn resolve(&self, path: &str) -> Result<Option<Entry<'_>>, String> {
        let parts = split_path(path)?;
        let Some((last, parents)) = parts.split_last() else {
            return Ok(Some(Entry::Root));
        };
        let mut folder_id = ROOT_FOLDER;
        for name in parents {
            match self
                .folders
                .iter()
                .find(|f| f.parent_id == folder_id && f.name == *name)
            {
                Some(f) => folder_id = &f.id,
                None => return Ok(None),
            }
        }
        if let Some(f) = self
            .folders
            .iter()
            .find(|f| f.parent_id == folder_id && f.name == *last)
        {
            return Ok(Some(Entry::Folder(f)));
        }
        Ok(self
            .files
            .iter()
            .find(|f| f.folder_id == folder_id && f.name == *last)
            .map(Entry::File))
    }
}

/// Join a folder path and a name.
pub fn join_path(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    }
}

/// Sort names the way people expect: case doesn't matter, ties broken by exact name.
fn sort_key(name: &str) -> (String, String) {
    (name.to_lowercase(), name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileState;

    fn folder(id: &str, parent: &str, name: &str) -> FolderInfo {
        FolderInfo {
            id: id.into(),
            parent_id: parent.into(),
            name: name.into(),
            created_at: 0,
        }
    }

    fn file(id: &str, folder_id: &str, name: &str) -> FileInfo {
        FileInfo {
            id: id.into(),
            name: name.into(),
            size: 1,
            blake3: String::new(),
            state: FileState::Available,
            folder_id: folder_id.into(),
            host_device_id: "d".into(),
            host_device_name: "dev".into(),
            host_online: true,
            host_last_seen: 0,
            available: true,
            moving_to: None,
            created_at: 0,
        }
    }

    fn lib() -> Library {
        Library {
            folders: vec![
                folder("p", "", "Photos"),
                folder("y", "p", "2026"),
                folder("d", "", "docs"),
            ],
            files: vec![
                file("1", "y", "beach.jpg"),
                file("2", "", "notes.txt"),
                file("3", "p", "B.jpg"),
            ],
        }
    }

    #[test]
    fn names_are_validated() {
        assert!(validate_name("holiday photo.jpg").is_ok());
        assert!(validate_name("résumé ✓.pdf").is_ok());
        for bad in ["", "   ", " a", "a ", ".", "..", "a/b", "a\\b", "a\nb"] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(validate_name(&"x".repeat(MAX_NAME_BYTES)).is_ok());
        assert!(validate_name(&"x".repeat(MAX_NAME_BYTES + 1)).is_err());
    }

    #[test]
    fn paths_split() {
        assert_eq!(split_path("/").unwrap(), Vec::<&str>::new());
        assert_eq!(split_path("").unwrap(), Vec::<&str>::new());
        assert_eq!(split_path("/Photos/2026/").unwrap(), vec!["Photos", "2026"]);
        assert!(split_path("Photos//2026").is_err());
        assert!(split_path("Photos/../x").is_err());
    }

    #[test]
    fn paths_resolve() {
        let l = lib();
        assert_eq!(l.resolve("/").unwrap(), Some(Entry::Root));
        assert!(matches!(l.resolve("Photos/2026").unwrap(), Some(Entry::Folder(f)) if f.id == "y"));
        assert!(matches!(l.resolve("Photos/2026/beach.jpg").unwrap(), Some(Entry::File(f)) if f.id == "1"));
        assert!(matches!(l.resolve("notes.txt").unwrap(), Some(Entry::File(f)) if f.id == "2"));
        assert_eq!(l.resolve("photos").unwrap(), None, "case-sensitive");
        assert_eq!(l.resolve("Photos/nope/beach.jpg").unwrap(), None);
        assert_eq!(l.resolve("notes.txt/x").unwrap(), None, "a file is not a folder");
    }

    #[test]
    fn paths_build_and_list() {
        let l = lib();
        assert_eq!(l.folder_path("y"), "Photos/2026");
        assert_eq!(l.folder_path(ROOT_FOLDER), "");
        assert_eq!(l.file_path(&l.files[0]), "Photos/2026/beach.jpg");
        let top: Vec<&str> = l.subfolders("").iter().map(|f| f.name.as_str()).collect();
        assert_eq!(top, vec!["docs", "Photos"], "sorted ignoring case");
        let under: Vec<&str> = l.files_under("p").iter().map(|f| f.id.as_str()).collect();
        assert_eq!(
            under,
            vec!["1", "3"],
            "Photos/2026/beach.jpg sorts before Photos/B.jpg"
        );
        assert_eq!(l.files_under("").len(), 3);
        let mut ids = l.folder_and_descendants("p");
        ids.sort();
        assert_eq!(ids, vec!["p", "y"]);
    }
}
