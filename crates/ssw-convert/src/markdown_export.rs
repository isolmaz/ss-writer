//! "Markdown with attachments" export: writes the document and every local file it references
//! (images, linked files) into a target folder, rewriting the paths to point at the copies.
//!
//! Copies go to `attachments/<file name>` next to the document. Links to Markdown notes,
//! external URLs, anchors and files that do not exist are left untouched (missing files are
//! reported).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ssw_core::links::readable_file;
use ssw_core::markdown::ast::{BlockKind, ImageKind, InlineKind, LinkKind, iter_inlines};
use ssw_core::markdown::{html_attribute, parse_document};

use crate::assets::is_external_url;
use crate::html::percent_encode_path;

/// Folder (relative to the exported document) that receives the copied files.
pub const ATTACHMENTS_DIR: &str = "attachments";

#[derive(Debug, thiserror::Error)]
pub enum MarkdownExportError {
    #[error("invalid document file name: {0}")]
    InvalidFileName(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// What an export did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// The written Markdown file.
    pub markdown_path: PathBuf,
    /// Paths of the copied files relative to the target folder (`attachments/x.png`).
    pub attachments: Vec<String>,
    /// Destinations that looked local but did not name an existing file.
    pub missing: Vec<String>,
}

/// The rewritten Markdown and the files to copy: `(source file, relative target path)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPlan {
    pub markdown: String,
    pub copies: Vec<(PathBuf, String)>,
    pub missing: Vec<String>,
}

/// `s` with its `%XX` escapes decoded (invalid escapes stay as they are; the bytes are read as
/// UTF-8, lossily).
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    char::from(b).to_digit(16).map(|d| d as u8)
}

fn is_note(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".md", ".markdown", ".mdx"]
        .iter()
        .any(|e| lower.ends_with(e))
}

/// `src` with other files at its links, images, `<img>` tags and link reference definitions:
/// `place` gets each destination as the parser reads it and returns the path (with `/`, not
/// encoded) to write there and the `#fragment` that stays behind it, or `None` to leave the
/// destination as it is.
pub fn rewrite_destinations(
    src: &str,
    place: &mut dyn FnMut(&str) -> Option<(String, &str)>,
) -> String {
    let doc = parse_document(src);
    // (start, end, destination as resolved by the parser)
    let mut refs: Vec<(usize, usize, &str)> = Vec::new();
    for block in doc.iter_blocks() {
        if let BlockKind::LinkReferenceDefinition(d) = &block.kind {
            refs.push((d.dest_range.start, d.dest_range.end, d.dest.as_str()));
        }
        for group in block.inline_groups() {
            for node in iter_inlines(group) {
                match &node.kind {
                    InlineKind::Link(l) => {
                        if let LinkKind::Inline { dest_range, .. } = &l.kind {
                            refs.push((dest_range.start, dest_range.end, l.dest.as_str()));
                        }
                    }
                    InlineKind::Image(i) => match &i.kind {
                        ImageKind::Inline { dest_range, .. } => {
                            refs.push((dest_range.start, dest_range.end, i.dest.as_str()));
                        }
                        ImageKind::Html => {
                            let tag = node.range.get(src).unwrap_or("");
                            let at = node.range.start;
                            refs.extend(
                                html_attribute(tag, "src")
                                    .map(|src| (at + src.start, at + src.end, i.dest.as_str())),
                            );
                        }
                        ImageKind::Reference { .. } => {}
                    },
                    _ => {}
                }
            }
        }
    }

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, dest) in refs {
        if let Some((path, fragment)) = place(dest) {
            edits.push((
                start,
                end,
                format!("{}{fragment}", percent_encode_path(&path)),
            ));
        }
    }
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    let mut markdown = src.to_string();
    for (start, end, text) in edits {
        markdown.replace_range(start..end, &text);
    }
    markdown
}

/// Plans the export of `src` (a document living in `source_dir`); copies go to
/// [`ATTACHMENTS_DIR`].
pub fn plan(src: &str, source_dir: &Path) -> ExportPlan {
    plan_with_folder(src, source_dir, ATTACHMENTS_DIR)
}

/// Plans like [`plan`], but the copies go to `folder` (relative to the exported document, `/`
/// separated, no trailing slash) instead of [`ATTACHMENTS_DIR`]: a TextBundle keeps its files
/// in `assets`.
pub fn plan_with_folder(src: &str, source_dir: &Path, folder: &str) -> ExportPlan {
    let mut targets: HashMap<PathBuf, String> = HashMap::new();
    let mut used_names: Vec<String> = Vec::new();
    let mut copies: Vec<(PathBuf, String)> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let markdown = rewrite_destinations(src, &mut |dest| {
        if dest.is_empty() || dest.starts_with('#') || is_external_url(dest) {
            return None;
        }
        let (path_part, suffix) = match dest.find('#') {
            Some(i) => (&dest[..i], &dest[i..]),
            None => (dest, ""),
        };
        let decoded = percent_decode(path_part);
        if decoded.is_empty() || is_note(&decoded) {
            return None;
        }
        let Some(full) = readable_file(source_dir, &decoded).filter(|file| file.is_file()) else {
            if !missing.iter().any(|known| known == dest) {
                missing.push(dest.to_string());
            }
            return None;
        };
        let rel = match targets.get(&full) {
            Some(rel) => rel.clone(),
            None => {
                let name = full
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let unique = unique_name(&name, &used_names);
                used_names.push(unique.to_lowercase());
                let rel = format!("{folder}/{unique}");
                targets.insert(full.clone(), rel.clone());
                copies.push((full, rel.clone()));
                rel
            }
        };
        Some((rel, suffix))
    });
    ExportPlan {
        markdown,
        copies,
        missing,
    }
}

/// `name`, a file name or a path with `/`, or `stem-2.ext`, `stem-3.ext`… when a
/// case-insensitive equal name is taken.
pub fn unique_name(name: &str, used_lowercase: &[String]) -> String {
    if !used_lowercase.contains(&name.to_lowercase()) {
        return name.to_string();
    }
    let file = name.rfind('/').map_or(0, |slash| slash + 1);
    let dot = name[file..].rfind('.').filter(|&dot| dot > 0);
    let (stem, ext) = name.split_at(dot.map_or(name.len(), |dot| file + dot));
    let mut n = 2u32;
    loop {
        let candidate = format!("{stem}-{n}{ext}");
        if !used_lowercase.contains(&candidate.to_lowercase()) {
            return candidate;
        }
        n += 1;
    }
}

/// Writes `file_name` (e.g. `note.md`) with the rewritten Markdown into `target_dir` and copies
/// the referenced files into `target_dir/attachments/`.
pub fn export_to_folder(
    src: &str,
    source_dir: &Path,
    target_dir: &Path,
    file_name: &str,
) -> Result<ExportReport, MarkdownExportError> {
    if file_name.is_empty()
        || file_name == ".."
        || file_name == "."
        || file_name.contains(['/', '\\', ':', '\0'])
    {
        return Err(MarkdownExportError::InvalidFileName(file_name.to_string()));
    }
    let plan = plan(src, source_dir);
    std::fs::create_dir_all(target_dir)?;
    if !plan.copies.is_empty() {
        // Every copy is `attachments/<file name>`, so one folder serves them all.
        std::fs::create_dir_all(target_dir.join(ATTACHMENTS_DIR))?;
    }
    let mut attachments = Vec::with_capacity(plan.copies.len());
    for (from, rel) in &plan.copies {
        std::fs::copy(from, target_dir.join(rel))?;
        attachments.push(rel.clone());
    }
    let markdown_path = target_dir.join(file_name);
    std::fs::write(&markdown_path, plan.markdown)?;
    Ok(ExportReport {
        markdown_path,
        attachments,
        missing: plan.missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_tree() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("img")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("img/a b.png"), b"AB").unwrap();
        std::fs::write(root.join("img/c.png"), b"C1").unwrap();
        std::fs::write(root.join("other/c.png"), b"C2").unwrap();
        std::fs::write(root.join("report.pdf"), b"PDF").unwrap();
        tmp
    }

    #[test]
    fn rewrites_images_links_html_and_definitions() {
        let tmp = source_tree();
        let md = "![a](img/a%20b.png \"t\") [pdf](report.pdf#page=2) ![c](img/c.png) ![c2](other/c.png) ![again](img/c.png)\n\n<img src=\"img/c.png\" width=\"10\">\n\n[ref]: report.pdf\n\n![r][ref]";
        let plan = plan(md, tmp.path());
        let expected = "![a](attachments/a%20b.png \"t\") [pdf](attachments/report.pdf#page=2) ![c](attachments/c.png) ![c2](attachments/c-2.png) ![again](attachments/c.png)\n\n<img src=\"attachments/c.png\" width=\"10\">\n\n[ref]: attachments/report.pdf\n\n![r][ref]";
        assert_eq!(plan.markdown, expected);
        let rels: Vec<&str> = plan.copies.iter().map(|(_, r)| r.as_str()).collect();
        assert_eq!(
            rels,
            [
                "attachments/a b.png",
                "attachments/report.pdf",
                "attachments/c.png",
                "attachments/c-2.png"
            ]
        );
        assert!(plan.missing.is_empty());
    }

    #[test]
    fn a_textbundle_plan_puts_the_copies_in_assets() {
        let tmp = source_tree();
        let md = "![a](img/a%20b.png) [pdf](report.pdf) ![c](img/c.png) ![c2](other/c.png)";
        let plan = plan_with_folder(md, tmp.path(), "assets");
        assert_eq!(
            plan.markdown,
            "![a](assets/a%20b.png) [pdf](assets/report.pdf) ![c](assets/c.png) ![c2](assets/c-2.png)"
        );
        let rels: Vec<&str> = plan.copies.iter().map(|(_, rel)| rel.as_str()).collect();
        assert_eq!(
            rels,
            [
                "assets/a b.png",
                "assets/report.pdf",
                "assets/c.png",
                "assets/c-2.png"
            ]
        );
        // The default plan is the same plan with the attachments folder.
        assert_eq!(
            plan_with_folder(md, tmp.path(), ATTACHMENTS_DIR),
            super::plan(md, tmp.path())
        );
    }

    #[test]
    fn leaves_untouched_what_is_not_a_local_attachment() {
        let tmp = source_tree();
        let md = "[web](https://x.y/a.png) [note](other.md) [anchor](#top) [empty]() ![gone](nope.png) ![gone2](nope.png) <img alt=\"x\"> <img src=gone.png>";
        let plan = plan(md, tmp.path());
        assert_eq!(plan.markdown, md);
        assert!(plan.copies.is_empty());
        assert_eq!(plan.missing, ["nope.png", "gone.png"]);
    }

    #[test]
    fn reference_links_are_rewritten_at_their_definition_only() {
        let tmp = source_tree();
        let md = "[r][ref] [short] <https://x.y/> www.x.y\n\n[ref]: report.pdf\n[short]: img/c.png";
        let plan = plan(md, tmp.path());
        assert_eq!(
            plan.markdown,
            "[r][ref] [short] <https://x.y/> www.x.y\n\n[ref]: attachments/report.pdf\n[short]: attachments/c.png"
        );
        let rels: Vec<&str> = plan.copies.iter().map(|(_, rel)| rel.as_str()).collect();
        assert_eq!(rels, ["attachments/report.pdf", "attachments/c.png"]);
    }

    #[test]
    fn absolute_paths_are_copied_too() {
        let tmp = source_tree();
        let abs = tmp.path().join("report.pdf");
        let md = format!("[x](<{}>)", abs.to_string_lossy().replace('\\', "/"));
        let elsewhere = tempfile::tempdir().unwrap();
        let plan = plan(&md, elsewhere.path());
        assert_eq!(plan.copies.len(), 1);
        assert!(
            plan.markdown.contains("attachments/report.pdf"),
            "{}",
            plan.markdown
        );
    }

    #[test]
    fn a_path_that_could_reach_another_computer_is_not_looked_up() {
        let tmp = source_tree();
        // Windows opens the file by its device path too, but such a path can name a share.
        let file = tmp.path().join("report.pdf");
        let device = format!("//./{}", file.to_string_lossy().replace('\\', "/"));
        assert!(Path::new(&device).is_file());
        let md = format!("[x](<{device}>)");
        let plan = plan(&md, tmp.path());
        assert_eq!(plan.markdown, md);
        assert!(plan.copies.is_empty());
        assert_eq!(plan.missing, [device]);
    }

    #[test]
    fn export_writes_document_and_copies() {
        let tmp = source_tree();
        let target = tempfile::tempdir().unwrap();
        let out = target.path().join("out");
        let report =
            export_to_folder("![a](img/c.png) ![m](nope.png)", tmp.path(), &out, "doc.md").unwrap();
        assert_eq!(report.markdown_path, out.join("doc.md"));
        assert_eq!(report.attachments, ["attachments/c.png"]);
        assert_eq!(report.missing, ["nope.png"]);
        assert_eq!(
            std::fs::read_to_string(out.join("doc.md")).unwrap(),
            "![a](attachments/c.png) ![m](nope.png)"
        );
        assert_eq!(std::fs::read(out.join("attachments/c.png")).unwrap(), b"C1");
    }

    #[test]
    fn a_document_without_attachments_gets_no_attachments_folder() {
        let tmp = source_tree();
        let target = tempfile::tempdir().unwrap();
        let report =
            export_to_folder("[web](https://x.y)", tmp.path(), target.path(), "d.md").unwrap();
        assert!(report.attachments.is_empty());
        assert_eq!(
            std::fs::read_to_string(target.path().join("d.md")).unwrap(),
            "[web](https://x.y)"
        );
        assert!(!target.path().join(ATTACHMENTS_DIR).exists());
    }

    #[test]
    fn export_failures_surface_as_io_errors_and_stop_the_export() {
        let tmp = source_tree();
        let md = "![a](img/c.png)";
        let io_error = |target: &Path| {
            export_to_folder(md, tmp.path(), target, "doc.md")
                .unwrap_err()
                .to_string()
        };

        // The target folder is a file.
        let target = tempfile::tempdir().unwrap();
        let file = target.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(io_error(&file).starts_with("i/o error: "));
        assert_eq!(std::fs::read(&file).unwrap(), b"x");

        // The attachments folder is a file.
        let blocked = target.path().join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join(ATTACHMENTS_DIR), b"y").unwrap();
        assert!(io_error(&blocked).starts_with("i/o error: "));
        assert!(!blocked.join("doc.md").exists());

        // The copy's destination is a folder.
        let occupied = target.path().join("occupied");
        std::fs::create_dir_all(occupied.join("attachments/c.png")).unwrap();
        assert!(io_error(&occupied).starts_with("i/o error: "));
        assert!(occupied.join("attachments/c.png").is_dir());
        assert!(!occupied.join("doc.md").exists());

        // The document's own file name is taken by a folder.
        let taken = target.path().join("taken");
        std::fs::create_dir_all(taken.join("doc.md")).unwrap();
        assert!(io_error(&taken).starts_with("i/o error: "));
        assert!(taken.join("doc.md").is_dir());
    }

    #[test]
    fn invalid_file_names_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in ["", ".", "..", "a/b.md", "a\\b.md", "c:x.md", "a\0b.md"] {
            assert!(
                matches!(
                    export_to_folder("x", tmp.path(), tmp.path(), bad),
                    Err(MarkdownExportError::InvalidFileName(n)) if n == bad
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn unique_names_are_case_insensitive_and_keep_extensions() {
        let used = vec![
            "a.png".to_string(),
            "a-2.png".to_string(),
            "noext".to_string(),
            ".hidden".to_string(),
            "v1.2/a".to_string(),
            "v1.2/.x".to_string(),
        ];
        let table = [
            ("b.png", "b.png"),
            ("A.PNG", "A-3.PNG"),
            ("noext", "noext-2"),
            (".hidden", ".hidden-2"),
            ("v1.2/A", "v1.2/A-2"),
            ("v1.2/.X", "v1.2/.X-2"),
        ];
        for (name, expected) in table {
            assert_eq!(unique_name(name, &used), expected);
        }
    }

    #[test]
    fn percent_decoding_handles_invalid_and_multibyte_sequences() {
        let table = [
            ("a%20b", "a b"),
            ("%C3%BC", "ü"),
            ("100%", "100%"),
            ("%zz1", "%zz1"),
            ("%4", "%4"),
            ("plain", "plain"),
        ];
        for (input, expected) in table {
            assert_eq!(percent_decode(input), expected, "{input}");
        }
    }

    #[test]
    fn html_src_detection() {
        let table = [
            ("<img src=\"a.png\">", Some("a.png")),
            ("<img alt=x src='b c.png' width=1>", Some("b c.png")),
            ("<img data-src=\"no\" src = \"yes\">", Some("yes")),
            ("<img srcset=\"a 1x\" src=\"b.png\">", Some("b.png")),
            ("<img src=bare.png>", Some("bare.png")),
            ("<img src = bare.png width=1>", Some("bare.png")),
            ("<img src=bare.png", Some("bare.png")),
            ("<img alt=\"the src=path\" src=\"a.png\">", Some("a.png")),
            (
                "<img title=\"set src = x\" src=\"assets/pic.png\">",
                Some("assets/pic.png"),
            ),
            // On lines of their own inside two block quotes.
            ("<img alt=x\n> > src=\"a.png\"\n> >>", Some("a.png")),
            ("<img alt=\"x\">", None),
            ("<img src=\"unterminated>", None),
        ];
        for (tag, expected) in table {
            let got = html_attribute(tag, "src").and_then(|value| value.get(tag));
            assert_eq!(got, expected, "{tag}");
        }
    }
}
