//! Whole-card scan over a real directory tree.

use std::fs;
use std::path::PathBuf;

use quire_core::library::{scan, DirSource, Entry, MAX_DEPTH};

struct Fs(PathBuf);

impl DirSource for Fs {
    type Key = String;
    type Error = std::io::Error;

    fn list(
        &mut self,
        path: &[String],
        visit: &mut dyn FnMut(Entry<'_, String>),
    ) -> std::io::Result<()> {
        let dir = path.iter().fold(self.0.clone(), |p, c| p.join(c));
        for e in fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let meta = e.metadata()?;
            visit(Entry {
                name: &name,
                key: name.clone(),
                is_dir: meta.is_dir(),
                size: meta.len() as u32,
            });
        }
        Ok(())
    }
}

#[test]
fn finds_books_in_root_and_folders_but_not_hidden_ones() {
    let sd = tempfile::tempdir().unwrap();
    let write = |p: &str| {
        let p = sd.path().join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    };
    write("root.epub");
    write("Gwynne, John/Malice.EPUB");
    write("books/series/one.epub");
    write("Gwynne, John/cover.jpg");
    write(".Trash-1000/files/deleted.epub");
    write(".crosspoint/x.epub");
    write("System Volume Information/y.epub");
    write("a/b/c/d/deep-enough.epub");
    write("a/b/c/d/e/too-deep.epub");
    assert_eq!(MAX_DEPTH, 4);

    let mut found = Vec::new();
    let stats = scan(&mut Fs(sd.path().into()), &mut |dir, e| {
        found.push(format!("{}/{}", dir.join("/"), e.name));
    })
    .unwrap();
    found.sort();

    assert_eq!(
        found,
        [
            "/root.epub",
            "Gwynne, John/Malice.EPUB",
            "a/b/c/d/deep-enough.epub",
            "books/series/one.epub",
        ]
    );
    assert_eq!(stats.books, 4);
    assert_eq!(stats.skipped_dirs, 1);
}

#[test]
fn unreadable_root_is_an_error() {
    let sd = tempfile::tempdir().unwrap();
    let missing = sd.path().join("nope");
    assert!(scan(&mut Fs(missing), &mut |_, _| {}).is_err());
}
