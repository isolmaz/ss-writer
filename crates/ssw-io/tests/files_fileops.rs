use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use ssw_io::fileops::{
    self, FileOpError, MAX_NAME_UTF16, NameError, NameStyle, copy_into, copy_tree, duplicate,
    free_name, move_into, new_file, new_folder, new_untitled_file, new_untitled_folder,
    validate_name,
};
use ssw_io::fs::{FaultFs, FileSystem, FsError, FsFailure, FsOp, RealFs, win32};

mod meddled_fs;
use meddled_fs::MeddledFs;

fn touch(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = RealFs
        .list_dir(dir)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    names.sort();
    names
}

#[test]
fn valid_names_pass() {
    let longest = "a".repeat(MAX_NAME_UTF16);
    for name in [
        "Notes.md",
        "a",
        " leading space.md",
        "İstanbul ışık.md",
        "emoji 😀.md",
        "CONSOLE.md",
        "COM0.txt",
        "COM10",
        "nul-ish.md",
        "dots.in.name.md",
        ".hidden",
        longest.as_str(),
    ] {
        assert_eq!(validate_name(name), Ok(()), "{name:?}");
    }
}

#[test]
fn invalid_names_name_the_violated_rule() {
    let too_long = "a".repeat(MAX_NAME_UTF16 + 1);
    // 128 astral characters are 256 UTF-16 units.
    let too_long_astral = "😀".repeat(128);
    let table: Vec<(&str, NameError)> = vec![
        ("", NameError::Empty),
        ("   ", NameError::Empty),
        (too_long.as_str(), NameError::TooLong),
        (too_long_astral.as_str(), NameError::TooLong),
        ("a<b", NameError::InvalidChar('<')),
        ("a>b", NameError::InvalidChar('>')),
        ("a:b", NameError::InvalidChar(':')),
        ("a\"b", NameError::InvalidChar('"')),
        ("a/b", NameError::InvalidChar('/')),
        ("a\\b", NameError::InvalidChar('\\')),
        ("a|b", NameError::InvalidChar('|')),
        ("a?b", NameError::InvalidChar('?')),
        ("a*b", NameError::InvalidChar('*')),
        ("tab\there", NameError::InvalidChar('\t')),
        ("nul\u{1}", NameError::InvalidChar('\u{1}')),
        ("name.", NameError::TrailingDotOrSpace),
        ("name ", NameError::TrailingDotOrSpace),
        (".", NameError::TrailingDotOrSpace),
        ("..", NameError::TrailingDotOrSpace),
        ("con", NameError::Reserved("CON".into())),
        ("CON", NameError::Reserved("CON".into())),
        ("Con.txt", NameError::Reserved("CON".into())),
        ("nul.tar.gz", NameError::Reserved("NUL".into())),
        ("aux", NameError::Reserved("AUX".into())),
        ("PRN.md", NameError::Reserved("PRN".into())),
        ("com1", NameError::Reserved("COM1".into())),
        ("COM9.md", NameError::Reserved("COM9".into())),
        ("lpt1", NameError::Reserved("LPT1".into())),
        ("LPT9.txt", NameError::Reserved("LPT9".into())),
        ("LPT1 .txt", NameError::Reserved("LPT1".into())),
        ("com².md", NameError::Reserved("COM²".into())),
    ];
    for (name, expected) in table {
        assert_eq!(validate_name(name), Err(expected), "{name:?}");
    }
}

#[test]
fn name_errors_have_readable_messages() {
    assert_eq!(NameError::Empty.to_string(), "the name is empty");
    assert_eq!(NameError::TooLong.to_string(), "the name is too long");
    assert_eq!(
        NameError::InvalidChar('?').to_string(),
        "the name contains the invalid character '?'"
    );
    assert_eq!(
        NameError::Reserved("CON".into()).to_string(),
        "CON is a reserved name"
    );
    assert_eq!(
        NameError::TrailingDotOrSpace.to_string(),
        "the name ends with a dot or a space"
    );
    let inside = FileOpError::IntoSelf(PathBuf::from("C:\\x"));
    assert_eq!(
        inside.to_string(),
        "cannot place a folder inside itself: C:\\x"
    );
}

#[test]
fn free_names_follow_each_style() {
    let dir = tempfile::tempdir().unwrap();
    let free =
        |stem: &str, ext: &str, style| free_name(&RealFs, dir.path(), stem, ext, style).unwrap();
    assert_eq!(free("Untitled", "md", NameStyle::Numbered), "Untitled.md");
    assert_eq!(free("note", "md", NameStyle::Copy), "note copy.md");
    assert_eq!(free("note", "md", NameStyle::Conflict), "note.md");

    touch(&dir.path().join("Untitled.md"), "");
    touch(&dir.path().join("note.md"), "");
    touch(&dir.path().join("note copy.md"), "");
    assert_eq!(free("Untitled", "md", NameStyle::Numbered), "Untitled 2.md");
    assert_eq!(free("note", "md", NameStyle::Copy), "note copy 2.md");
    assert_eq!(free("note", "md", NameStyle::Conflict), "note (2).md");

    touch(&dir.path().join("note (2).md"), "");
    touch(&dir.path().join("note copy 2.md"), "");
    assert_eq!(free("note", "md", NameStyle::Conflict), "note (3).md");
    assert_eq!(free("note", "md", NameStyle::Copy), "note copy 3.md");
    // Folders and extensionless files have no extension to append.
    std::fs::create_dir(dir.path().join("New folder")).unwrap();
    assert_eq!(free("New folder", "", NameStyle::Numbered), "New folder 2");
    // Names match case-insensitively like NTFS does.
    touch(&dir.path().join("CASE.md"), "");
    assert_eq!(free("case", "md", NameStyle::Conflict), "case (2).md");
}

#[test]
fn free_name_stops_at_unexpected_errors() {
    let dir = tempfile::tempdir().unwrap();
    let fault = FaultFs::new();
    fault.fail(FsOp::Metadata, FsFailure::AccessDenied, 1);
    assert!(matches!(
        free_name(&fault, dir.path(), "a", "md", NameStyle::Numbered),
        Err(FsError::AccessDenied(_))
    ));
}

#[test]
fn rename_changes_the_name_inside_the_same_folder() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.md");
    touch(&path, "content");
    let renamed = fileops::rename(&RealFs, &path, "b.md").unwrap();
    assert_eq!(renamed, dir.path().join("b.md"));
    assert_eq!(std::fs::read_to_string(&renamed).unwrap(), "content");
    assert_eq!(names(dir.path()), ["b.md"]);

    // The same name is a no-op.
    assert_eq!(fileops::rename(&RealFs, &renamed, "b.md").unwrap(), renamed);
    assert_eq!(names(dir.path()), ["b.md"]);

    // A case-only change really renames.
    let upper = fileops::rename(&RealFs, &renamed, "B.md").unwrap();
    assert_eq!(names(dir.path()), ["B.md"]);
    assert_eq!(std::fs::read_to_string(upper).unwrap(), "content");
}

#[test]
fn rename_validates_names_and_refuses_to_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.md");
    touch(&path, "a");
    touch(&dir.path().join("taken.md"), "taken");
    assert_eq!(
        fileops::rename(&RealFs, &path, "con.md"),
        Err(FileOpError::Name(NameError::Reserved("CON".into())))
    );
    assert_eq!(
        fileops::rename(&RealFs, &path, "a/b.md"),
        Err(FileOpError::Name(NameError::InvalidChar('/')))
    );
    assert_eq!(
        fileops::rename(&RealFs, &path, "taken.md"),
        Err(FileOpError::Fs(FsError::AlreadyExists(
            dir.path().join("taken.md")
        )))
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("taken.md")).unwrap(),
        "taken"
    );
    assert_eq!(names(dir.path()), ["a.md", "taken.md"]);
    let missing = dir.path().join("missing.md");
    assert!(matches!(
        fileops::rename(&RealFs, &missing, "x.md"),
        Err(FileOpError::Fs(FsError::NotFound(_)))
    ));
}

#[test]
fn new_files_and_folders() {
    let dir = tempfile::tempdir().unwrap();
    let file = new_file(&RealFs, dir.path(), "note.md", b"# Hi\n").unwrap();
    assert_eq!(file, dir.path().join("note.md"));
    assert_eq!(std::fs::read(&file).unwrap(), b"# Hi\n");
    assert_eq!(
        new_file(&RealFs, dir.path(), "note.md", b"other"),
        Err(FileOpError::Fs(FsError::AlreadyExists(file.clone())))
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"# Hi\n");
    assert_eq!(
        new_file(&RealFs, dir.path(), "bad?.md", b""),
        Err(FileOpError::Name(NameError::InvalidChar('?')))
    );

    let folder = new_folder(&RealFs, dir.path(), "Notes").unwrap();
    assert!(folder.is_dir());
    assert_eq!(
        new_folder(&RealFs, dir.path(), "Notes"),
        Err(FileOpError::Fs(FsError::AlreadyExists(folder.clone())))
    );
    assert_eq!(
        new_folder(&RealFs, dir.path(), "NUL"),
        Err(FileOpError::Name(NameError::Reserved("NUL".into())))
    );
    let missing_parent = dir.path().join("missing");
    assert!(matches!(
        new_folder(&RealFs, &missing_parent, "x"),
        Err(FileOpError::Fs(FsError::NotFound(_)))
    ));
}

#[test]
fn untitled_files_and_folders_count_up() {
    let dir = tempfile::tempdir().unwrap();
    let first = new_untitled_file(&RealFs, dir.path(), "md").unwrap();
    let second = new_untitled_file(&RealFs, dir.path(), "md").unwrap();
    let text = new_untitled_file(&RealFs, dir.path(), "txt").unwrap();
    assert_eq!(first, dir.path().join("Untitled.md"));
    assert_eq!(second, dir.path().join("Untitled 2.md"));
    assert_eq!(text, dir.path().join("Untitled.txt"));
    assert_eq!(std::fs::metadata(&first).unwrap().len(), 0);

    let folder = new_untitled_folder(&RealFs, dir.path(), "New folder").unwrap();
    let next = new_untitled_folder(&RealFs, dir.path(), "New folder").unwrap();
    assert_eq!(folder, dir.path().join("New folder"));
    assert_eq!(next, dir.path().join("New folder 2"));
    assert!(next.is_dir());
    let fault = FaultFs::new();
    fault.fail(FsOp::Metadata, FsFailure::SharingViolation, 1);
    assert!(matches!(
        new_untitled_file(&fault, dir.path(), "md"),
        Err(FileOpError::Fs(FsError::SharingViolation(_)))
    ));
    fault.fail(FsOp::Metadata, FsFailure::SharingViolation, 1);
    assert!(matches!(
        new_untitled_folder(&fault, dir.path(), "New folder"),
        Err(FileOpError::Fs(FsError::SharingViolation(_)))
    ));
}

fn sample_tree(root: &Path) {
    touch(&root.join("top.md"), "top");
    touch(&root.join("a").join("one.md"), "one");
    touch(&root.join("a").join("b").join("two.txt"), "two");
    std::fs::create_dir_all(root.join("empty")).unwrap();
}

fn tree_listing(root: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in RealFs.list_dir(dir).unwrap() {
            let path = dir.join(&entry.name);
            let relative = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if entry.meta.is_dir() {
                out.push(format!("{relative}\\"));
                walk(base, &path, out);
            } else {
                out.push(format!(
                    "{relative}={}",
                    std::fs::read_to_string(&path).unwrap()
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn trees_are_copied_recursively() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src");
    sample_tree(&source);
    let copy = dir.path().join("copy");
    copy_tree(&RealFs, &source, &copy).unwrap();
    assert_eq!(tree_listing(&copy), tree_listing(&source));
    assert_eq!(
        tree_listing(&copy),
        [
            "a\\",
            "a\\b\\",
            "a\\b\\two.txt=two",
            "a\\one.md=one",
            "empty\\",
            "top.md=top"
        ]
    );

    assert_eq!(
        copy_tree(&RealFs, &source, &copy),
        Err(FsError::AlreadyExists(copy.clone()))
    );
    let ghost = dir.path().join("ghost");
    assert!(matches!(
        copy_tree(&RealFs, &ghost, &dir.path().join("ghost-copy")),
        Err(FsError::NotFound(_))
    ));
}

/// What another program does to the disk after a call ([`MeddledFs`]).
type Meddle = fn(&Path);

/// A directory junction (needs no privilege) at `link` pointing at `target`.
fn junction(link: &Path, target: &Path) {
    let made = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .creation_flags(0x0800_0000)
        .output()
        .unwrap();
    assert!(made.status.success(), "mklink /J failed: {made:?}");
}

/// A folder `src` (the sample tree) with a junction `link` to a folder `outside` and a junction
/// `loop` back to `src` itself. Returns `(src, outside)`.
fn tree_with_junctions(dir: &Path) -> (PathBuf, PathBuf) {
    let outside = dir.join("outside");
    touch(&outside.join("keep.md"), "keep");
    touch(&outside.join("deep").join("more.md"), "more");
    let source = dir.join("src");
    sample_tree(&source);
    junction(&source.join("link"), &outside);
    junction(&source.join("loop"), &source);
    assert_eq!(names(&source), ["a", "empty", "link", "loop", "top.md"]);
    (source, outside)
}

fn assert_outside_is_intact(outside: &Path) {
    let deep = outside.join("deep").join("more.md");
    let keep = std::fs::read_to_string(outside.join("keep.md")).unwrap();
    let more = std::fs::read_to_string(deep).unwrap();
    assert_eq!((keep.as_str(), more.as_str()), ("keep", "more"));
}

#[test]
fn copying_a_tree_leaves_out_the_links_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let (source, outside) = tree_with_junctions(dir.path());
    let copy = dir.path().join("copy");
    copy_tree(&RealFs, &source, &copy).unwrap();
    assert_eq!(
        tree_listing(&copy),
        [
            "a\\",
            "a\\b\\",
            "a\\b\\two.txt=two",
            "a\\one.md=one",
            "empty\\",
            "top.md=top"
        ]
    );
    assert_outside_is_intact(&outside);
    // The junctions go first so that the cleanup of the folder never walks through them.
    std::fs::remove_dir(source.join("link")).unwrap();
    std::fs::remove_dir(source.join("loop")).unwrap();
}

#[test]
fn moving_a_tree_across_volumes_does_not_copy_or_delete_what_its_links_point_to() {
    let dir = tempfile::tempdir().unwrap();
    let (source, outside) = tree_with_junctions(dir.path());
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let fault = FaultFs::new();
    fault.fail(FsOp::Rename, FsFailure::Code(win32::NOT_SAME_DEVICE), 1);
    let moved = move_into(&fault, &source, &out).unwrap();
    assert_eq!(moved, out.join("src"));
    assert_eq!(names(&moved), ["a", "empty", "top.md"]);
    assert!(!source.exists());
    assert_outside_is_intact(&outside);

    // A link itself stays where it is: copying it across volumes would copy its target.
    let alias = dir.path().join("alias");
    junction(&alias, &outside);
    fault.fail(FsOp::Rename, FsFailure::Code(win32::NOT_SAME_DEVICE), 1);
    assert_eq!(
        move_into(&fault, &alias, &out),
        Err(FileOpError::Fs(FsError::Os {
            code: win32::NOT_SAME_DEVICE,
            path: out.join("alias")
        }))
    );
    assert!(alias.exists());
    assert_eq!(names(&out), ["src"]);
    assert_outside_is_intact(&outside);
    std::fs::remove_dir(&alias).unwrap();
}

#[test]
fn moving_a_tree_across_volumes_stops_at_the_first_failing_call() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src");
    let fault = FaultFs::new();
    // (failing call, failure, whether every file is still in the source)
    let steps = [
        (FsOp::CopyFile, FsFailure::DiskFull, true),
        (FsOp::ListDir, FsFailure::AccessDenied, true),
        (FsOp::DeleteFile, FsFailure::AccessDenied, true),
        (FsOp::RemoveDir, FsFailure::SharingViolation, false),
    ];
    for (index, (op, failure, complete)) in steps.into_iter().enumerate() {
        sample_tree(&source);
        let before = tree_listing(&source);
        let out = dir.path().join(format!("out{index}"));
        std::fs::create_dir(&out).unwrap();
        fault.fail(FsOp::Rename, FsFailure::Code(win32::NOT_SAME_DEVICE), 1);
        fault.fail(op, failure, 1);
        assert!(move_into(&fault, &source, &out).is_err(), "{op:?}");
        assert_eq!(tree_listing(&source) == before, complete, "{op:?}");
        // What is gone from the source is in the copy.
        let copied = tree_listing(&out.join("src"));
        let kept = tree_listing(&source);
        assert!(
            before
                .iter()
                .all(|item| kept.contains(item) || copied.contains(item)),
            "{op:?}"
        );
        fault.clear();
    }
    // The last folder of the source goes last: failing to remove it is an error too.
    let out = dir.path().join("last");
    std::fs::create_dir(&out).unwrap();
    sample_tree(&source);
    fault.fail(FsOp::Rename, FsFailure::Code(win32::NOT_SAME_DEVICE), 1);
    fault.fail_for_path(FsOp::RemoveDir, &source, FsFailure::SharingViolation, 1);
    assert_eq!(
        move_into(&fault, &source, &out),
        Err(FileOpError::Fs(FsError::SharingViolation(source.clone())))
    );
    assert!(tree_listing(&source).is_empty());
}

#[test]
fn a_folder_that_is_replaced_during_a_move_stops_it_and_what_replaced_it_stays() {
    /// Puts a link to `outside` in the place of the folder `b` next to `copied`.
    fn link_b(copied: &Path) {
        let folder = copied.with_file_name("b");
        std::fs::remove_dir(&folder).unwrap();
        let root = copied.parent().unwrap().parent().unwrap();
        junction(&folder, &root.join("outside"));
    }
    /// Puts a file in the place of the folder `b` next to `copied`.
    fn file_b(copied: &Path) {
        let folder = copied.with_file_name("b");
        std::fs::remove_dir(&folder).unwrap();
        std::fs::write(&folder, "a file").unwrap();
    }
    // What another program does after which file is copied, what is left in the source and what is
    // in the copy: `b` is replaced after it was listed, and after it was copied.
    let copied_all = ["src\\", "src\\a.md=a", "src\\b\\", "src\\c.md=c"];
    let cases: [(Meddle, &[&str], &[&str]); 4] = [
        (
            |copied| {
                if copied.ends_with("a.md") {
                    link_b(copied);
                }
            },
            &["a.md", "b", "c.md"],
            &copied_all[..2],
        ),
        (
            |copied| {
                if copied.ends_with("c.md") {
                    link_b(copied);
                }
            },
            &["a.md", "b"],
            &copied_all,
        ),
        (
            |copied| {
                if copied.ends_with("c.md") {
                    file_b(copied);
                }
            },
            &["a.md", "b"],
            &copied_all,
        ),
        (
            |copied| {
                if copied.ends_with("a.md") {
                    file_b(copied);
                }
            },
            &["a.md", "b", "c.md"],
            &copied_all[..2],
        ),
    ];
    for (meddle, left, copy) in cases {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let source = dir.path().join("src");
        touch(&source.join("a.md"), "a");
        std::fs::create_dir(source.join("b")).unwrap();
        touch(&source.join("c.md"), "c");
        let outside = dir.path().join("outside");
        touch(&outside.join("keep.md"), "keep");
        touch(&outside.join("deep").join("more.md"), "more");
        let disk = MeddledFs {
            inner: FaultFs::new(),
            meddle,
        };
        let not_same = FsFailure::Code(win32::NOT_SAME_DEVICE);
        disk.inner.fail(FsOp::Rename, not_same, 1);
        let moved = move_into(&disk, &source, &out);
        assert_outside_is_intact(&outside);
        let replaced = source.join("b");
        assert_eq!(
            moved,
            Err(FileOpError::Fs(FsError::NotFound(replaced.clone())))
        );
        assert_eq!(names(&source), left);
        assert_eq!(tree_listing(&out), copy);
        // The link goes first so that the cleanup of the folder never walks through it.
        if replaced.is_dir() {
            std::fs::remove_dir(&replaced).unwrap();
        }
    }
}

#[test]
fn a_folder_that_became_a_link_right_before_it_is_copied_is_not_moved() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let source = dir.path().join("src");
    touch(&source.join("a.md"), "a");
    let outside = dir.path().join("outside");
    touch(&outside.join("keep.md"), "keep");
    touch(&outside.join("deep").join("more.md"), "more");
    // While Windows refuses to rename the folder, another program puts a link in its place.
    let disk = MeddledFs {
        inner: FaultFs::new(),
        meddle: |renamed| {
            std::fs::remove_dir_all(renamed).unwrap();
            junction(renamed, &renamed.with_file_name("outside"));
        },
    };
    let not_same = FsFailure::Code(win32::NOT_SAME_DEVICE);
    disk.inner.fail(FsOp::Rename, not_same, 1);
    let moved = move_into(&disk, &source, &out);
    assert_outside_is_intact(&outside);
    assert_eq!(
        moved,
        Err(FileOpError::Fs(FsError::Os {
            code: win32::NOT_SAME_DEVICE,
            path: out.join("src")
        }))
    );
    assert!(names(&out).is_empty(), "nothing was copied");
    assert_eq!(names(&source), ["deep", "keep.md"], "the link stays");
    std::fs::remove_dir(&source).unwrap();
}

#[test]
fn files_are_not_deleted_through_a_folder_that_became_a_link_while_it_was_copied() {
    // While the last file is copied, another program moves its folder to `outside` and leaves a
    // link in its place, so every path in the folder still leads to an unchanged file.
    let meddle: Meddle = |copied| {
        if copied.ends_with("keep.md") {
            let folder = copied.parent().unwrap();
            let mut above = copied.ancestors();
            let root = above.find(|path| path.join("out").exists()).unwrap();
            let outside = root.join("outside");
            std::fs::rename(folder, &outside).unwrap();
            junction(folder, &outside);
        }
    };
    // The moved folder itself and a folder in it.
    for linked in ["src", "src\\b"] {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let source = dir.path().join("src");
        let folder = dir.path().join(linked);
        touch(&folder.join("keep.md"), "keep");
        touch(&folder.join("deep").join("more.md"), "more");
        let disk = MeddledFs {
            inner: FaultFs::new(),
            meddle,
        };
        let not_same = FsFailure::Code(win32::NOT_SAME_DEVICE);
        disk.inner.fail(FsOp::Rename, not_same, 1);
        let moved = move_into(&disk, &source, &out);
        assert_outside_is_intact(&dir.path().join("outside"));
        assert_eq!(
            moved,
            Err(FileOpError::Fs(FsError::NotFound(folder.clone())))
        );
        assert_eq!(
            tree_listing(&out.join(linked)),
            ["deep\\", "deep\\more.md=more", "keep.md=keep"]
        );
        assert_eq!(names(&folder), ["deep", "keep.md"], "the link stays");
        std::fs::remove_dir(&folder).unwrap();
    }
}

#[test]
fn nothing_is_copied_through_a_folder_that_became_a_link_while_it_was_copied() {
    /// Once `keep.md` is copied, another program moves the folder `levels` above it to `moved`
    /// and leaves a link to `other` in its place.
    fn relocate(copied: &Path, levels: usize) {
        if copied.ends_with("src\\b\\keep.md") {
            let root = copied.ancestors().nth(3).unwrap();
            let folder = copied.ancestors().nth(levels).unwrap();
            std::fs::rename(folder, root.join("moved")).unwrap();
            junction(folder, &root.join("other"));
        }
    }
    // The folder that is being copied and the moved folder around it.
    let cases: [(&str, Meddle, &[&str]); 2] = [
        (
            "src\\b",
            |copied| relocate(copied, 1),
            &["keep.md=mine", "z.md=mine"],
        ),
        (
            "src",
            |copied| relocate(copied, 2),
            &["b\\", "b\\keep.md=mine", "b\\z.md=mine"],
        ),
    ];
    for (linked, meddle, originals) in cases {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let source = dir.path().join("src");
        let folder = source.join("b");
        touch(&folder.join("keep.md"), "mine");
        touch(&folder.join("z.md"), "mine");
        // The link leads to other content under the names that are still to be copied.
        let other = dir.path().join("other");
        touch(&other.join("z.md"), "foreign");
        touch(&other.join("b").join("z.md"), "foreign");
        let disk = MeddledFs {
            inner: FaultFs::new(),
            meddle,
        };
        let not_same = FsFailure::Code(win32::NOT_SAME_DEVICE);
        disk.inner.fail(FsOp::Rename, not_same, 1);
        assert_eq!(
            move_into(&disk, &source, &out),
            Err(FileOpError::Fs(FsError::NotFound(folder))),
            "{linked}"
        );
        assert_eq!(
            tree_listing(&out),
            ["src\\", "src\\b\\", "src\\b\\keep.md=mine"],
            "{linked}"
        );
        assert_eq!(tree_listing(&dir.path().join("moved")), originals);
        assert_eq!(
            tree_listing(&other),
            ["b\\", "b\\z.md=foreign", "z.md=foreign"]
        );
        std::fs::remove_dir(dir.path().join(linked)).unwrap();
    }
}

#[test]
fn moving_a_tree_across_volumes_keeps_what_another_program_wrote_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let docs = dir.path().join("docs");
    sample_tree(&docs);
    // While `one.md` is copied, another program adds a note next to it and extends it.
    let disk = MeddledFs {
        inner: FaultFs::new(),
        meddle: |source| {
            if source.ends_with("one.md") {
                std::fs::write(source.with_file_name("late.md"), "late").unwrap();
                std::fs::write(source, "one, extended").unwrap();
            }
        },
    };
    let not_same = FsFailure::Code(win32::NOT_SAME_DEVICE);
    disk.inner.fail(FsOp::Rename, not_same, 1);
    assert_eq!(
        move_into(&disk, &docs, &out),
        Err(FileOpError::Fs(FsError::DirectoryNotEmpty(docs.join("a"))))
    );
    assert_eq!(
        tree_listing(&docs),
        ["a\\", "a\\late.md=late", "a\\one.md=one, extended"],
        "the new note and the change are not deleted"
    );
    assert_eq!(
        tree_listing(&out.join("docs")),
        [
            "a\\",
            "a\\b\\",
            "a\\b\\two.txt=two",
            "a\\one.md=one",
            "empty\\",
            "top.md=top"
        ]
    );
}

#[test]
fn duplicate_names_the_copy_next_to_the_original() {
    let dir = tempfile::tempdir().unwrap();
    touch(&dir.path().join("doc.md"), "doc");
    touch(&dir.path().join("a.b.md"), "dotted");
    touch(&dir.path().join("README"), "readme");
    let first = duplicate(&RealFs, &dir.path().join("doc.md")).unwrap();
    let second = duplicate(&RealFs, &dir.path().join("doc.md")).unwrap();
    assert_eq!(first, dir.path().join("doc copy.md"));
    assert_eq!(second, dir.path().join("doc copy 2.md"));
    assert_eq!(std::fs::read_to_string(&second).unwrap(), "doc");
    assert_eq!(
        duplicate(&RealFs, &dir.path().join("a.b.md")).unwrap(),
        dir.path().join("a.b copy.md")
    );
    assert_eq!(
        duplicate(&RealFs, &dir.path().join("README")).unwrap(),
        dir.path().join("README copy")
    );
    // Duplicating a copy keeps counting from its own name.
    assert_eq!(
        duplicate(&RealFs, &first).unwrap(),
        dir.path().join("doc copy copy.md")
    );
}

#[test]
fn duplicating_a_folder_copies_everything_below_it() {
    let dir = tempfile::tempdir().unwrap();
    sample_tree(&dir.path().join("notes"));
    sample_tree(&dir.path().join("v1.2"));
    let copy = duplicate(&RealFs, &dir.path().join("notes")).unwrap();
    let again = duplicate(&RealFs, &dir.path().join("notes")).unwrap();
    assert_eq!(copy, dir.path().join("notes copy"));
    assert_eq!(again, dir.path().join("notes copy 2"));
    assert_eq!(tree_listing(&copy), tree_listing(&dir.path().join("notes")));
    // A dot in a folder name is not an extension.
    assert_eq!(
        duplicate(&RealFs, &dir.path().join("v1.2")).unwrap(),
        dir.path().join("v1.2 copy")
    );
}

#[test]
fn duplicate_reports_failures() {
    let dir = tempfile::tempdir().unwrap();
    touch(&dir.path().join("doc.md"), "doc");
    assert!(matches!(
        duplicate(&RealFs, &dir.path().join("missing.md")),
        Err(FileOpError::Fs(FsError::NotFound(_)))
    ));
    let fault = FaultFs::new();
    fault.fail(FsOp::CopyFile, FsFailure::DiskFull, 1);
    assert!(matches!(
        duplicate(&fault, &dir.path().join("doc.md")),
        Err(FileOpError::Fs(FsError::DiskFull(_)))
    ));
    assert_eq!(names(dir.path()), ["doc.md"]);
}

#[test]
fn copy_into_resolves_name_clashes() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    touch(&dir.path().join("a.md"), "source");
    touch(&dir.path().join("README"), "readme");

    let first = copy_into(&RealFs, &dir.path().join("a.md"), &out).unwrap();
    let second = copy_into(&RealFs, &dir.path().join("a.md"), &out).unwrap();
    let third = copy_into(&RealFs, &dir.path().join("a.md"), &out).unwrap();
    assert_eq!(first, out.join("a.md"));
    assert_eq!(second, out.join("a (2).md"));
    assert_eq!(third, out.join("a (3).md"));
    assert_eq!(std::fs::read_to_string(&third).unwrap(), "source");
    assert!(
        dir.path().join("a.md").exists(),
        "a copy leaves the original"
    );

    copy_into(&RealFs, &dir.path().join("README"), &out).unwrap();
    assert_eq!(
        copy_into(&RealFs, &dir.path().join("README"), &out).unwrap(),
        out.join("README (2)")
    );
}

#[test]
fn copy_into_copies_folders_but_not_into_themselves() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    sample_tree(&dir.path().join("docs"));
    let copied = copy_into(&RealFs, &dir.path().join("docs"), &out).unwrap();
    let clash = copy_into(&RealFs, &dir.path().join("docs"), &out).unwrap();
    assert_eq!(copied, out.join("docs"));
    assert_eq!(clash, out.join("docs (2)"));
    assert_eq!(
        tree_listing(&copied),
        tree_listing(&dir.path().join("docs"))
    );

    let docs = dir.path().join("docs");
    let into_self = Err(FileOpError::IntoSelf(docs.clone()));
    assert_eq!(copy_into(&RealFs, &docs, &docs), into_self);
    assert_eq!(copy_into(&RealFs, &docs, &docs.join("a")), into_self);
    assert_eq!(
        copy_into(&RealFs, &docs, &docs.join("a").join("b")),
        into_self
    );
    let shouting = PathBuf::from(docs.to_string_lossy().to_uppercase()).join("A");
    assert_eq!(copy_into(&RealFs, &docs, &shouting), into_self);
    assert!(!docs.join("a").join("docs").exists());

    // A sibling whose name merely starts with the same letters is a different folder.
    let sibling = dir.path().join("docs-archive");
    std::fs::create_dir(&sibling).unwrap();
    assert_eq!(
        copy_into(&RealFs, &docs, &sibling).unwrap(),
        sibling.join("docs")
    );
    assert!(matches!(
        copy_into(&RealFs, &dir.path().join("missing"), &out),
        Err(FileOpError::Fs(FsError::NotFound(_)))
    ));
}

#[test]
fn move_into_moves_files_and_resolves_clashes() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    touch(&dir.path().join("a.md"), "first");
    let moved = move_into(&RealFs, &dir.path().join("a.md"), &out).unwrap();
    assert_eq!(moved, out.join("a.md"));
    assert!(!dir.path().join("a.md").exists());
    assert_eq!(std::fs::read_to_string(&moved).unwrap(), "first");

    touch(&dir.path().join("a.md"), "second");
    let clash = move_into(&RealFs, &dir.path().join("a.md"), &out).unwrap();
    assert_eq!(clash, out.join("a (2).md"));
    assert_eq!(std::fs::read_to_string(out.join("a.md")).unwrap(), "first");
    assert_eq!(std::fs::read_to_string(&clash).unwrap(), "second");
}

#[test]
fn moving_into_the_current_folder_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    touch(&dir.path().join("a.md"), "a");
    let file = dir.path().join("a.md");
    let same = move_into(&RealFs, &file, dir.path()).unwrap();
    assert_eq!(same, file);
    // The same folder in another spelling.
    let shouting = PathBuf::from(dir.path().to_string_lossy().to_uppercase());
    assert_eq!(move_into(&RealFs, &file, &shouting).unwrap(), file);
    assert_eq!(names(dir.path()), ["a.md"]);
}

#[test]
fn move_into_moves_folders_but_not_into_themselves() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    sample_tree(&dir.path().join("docs"));
    let before = tree_listing(&dir.path().join("docs"));
    let docs = dir.path().join("docs");

    let into_self = Err(FileOpError::IntoSelf(docs.clone()));
    assert_eq!(move_into(&RealFs, &docs, &docs), into_self);
    assert_eq!(move_into(&RealFs, &docs, &docs.join("a")), into_self);
    assert_eq!(tree_listing(&docs), before, "nothing moved");

    let moved = move_into(&RealFs, &docs, &out).unwrap();
    assert_eq!(moved, out.join("docs"));
    assert!(!docs.exists());
    assert_eq!(tree_listing(&moved), before);
    assert!(matches!(
        move_into(&RealFs, &docs, &out),
        Err(FileOpError::Fs(FsError::NotFound(_)))
    ));
}

#[test]
fn folders_that_cannot_be_renamed_across_volumes_are_copied_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    sample_tree(&dir.path().join("docs"));
    let before = tree_listing(&dir.path().join("docs"));
    let fault = FaultFs::new();
    fault.fail(FsOp::Rename, FsFailure::Code(win32::NOT_SAME_DEVICE), 1);
    let moved = move_into(&fault, &dir.path().join("docs"), &out).unwrap();
    assert_eq!(moved, out.join("docs"));
    assert_eq!(tree_listing(&moved), before);
    assert!(!dir.path().join("docs").exists());
    assert_eq!(fault.calls(FsOp::Rename), 1);
}

#[test]
fn other_rename_failures_are_passed_on_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    touch(&dir.path().join("a.md"), "a");
    let fault = FaultFs::new();
    fault.fail(FsOp::Rename, FsFailure::AccessDenied, 1);
    assert_eq!(
        move_into(&fault, &dir.path().join("a.md"), &out),
        Err(FileOpError::Fs(FsError::AccessDenied(out.join("a.md"))))
    );
    assert!(dir.path().join("a.md").exists());
    fault.fail(FsOp::Rename, FsFailure::Code(1234), 1);
    assert_eq!(
        move_into(&fault, &dir.path().join("a.md"), &out),
        Err(FileOpError::Fs(FsError::Os {
            code: 1234,
            path: out.join("a.md")
        }))
    );
}

#[test]
fn duplicate_copy_and_move_report_the_failing_step() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let file = dir.path().join("a.md");
    touch(&file, "a");
    let fault = FaultFs::new();

    // Looking for a free name fails.
    let copy_name = dir.path().join("a copy.md");
    fault.fail_for_path(FsOp::Metadata, &copy_name, FsFailure::AccessDenied, 1);
    assert_eq!(
        duplicate(&fault, &file),
        Err(FileOpError::Fs(FsError::AccessDenied(copy_name)))
    );
    let clash = out.join("a.md");
    fault.fail_for_path(FsOp::Metadata, &clash, FsFailure::AccessDenied, 2);
    assert_eq!(
        copy_into(&fault, &file, &out),
        Err(FileOpError::Fs(FsError::AccessDenied(clash.clone())))
    );
    assert_eq!(
        move_into(&fault, &file, &out),
        Err(FileOpError::Fs(FsError::AccessDenied(clash.clone())))
    );
    assert!(file.exists());
    assert!(names(&out).is_empty());

    // The copy itself fails.
    fault.fail(FsOp::CopyFile, FsFailure::DiskFull, 1);
    assert_eq!(
        copy_into(&fault, &file, &out),
        Err(FileOpError::Fs(FsError::DiskFull(clash)))
    );
    assert!(names(&out).is_empty());

    // A folder that has to be copied across volumes: the copy fails, then (with the copy
    // done) the removal of the original fails and both trees stay.
    let docs = dir.path().join("docs");
    sample_tree(&docs);
    fault.fail(FsOp::Rename, FsFailure::Code(win32::NOT_SAME_DEVICE), 1);
    fault.fail(FsOp::CopyFile, FsFailure::DiskFull, 1);
    assert!(matches!(
        move_into(&fault, &docs, &out),
        Err(FileOpError::Fs(FsError::DiskFull(_)))
    ));
    assert!(docs.exists());
    fault.fail(FsOp::Rename, FsFailure::Code(win32::NOT_SAME_DEVICE), 1);
    fault.fail(FsOp::DeleteFile, FsFailure::AccessDenied, 1);
    assert!(matches!(
        move_into(&fault, &docs, &out),
        Err(FileOpError::Fs(FsError::AccessDenied(_)))
    ));
    assert!(docs.join("top.md").exists());
    assert!(out.join("docs (2)").join("top.md").exists());
}
