# Changelog

All notable changes to SS Writer are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-27

### Added

- The first start creates `Documents\SS Writer` with a welcome document and opens it. A portable copy, a start that names a file or folder, and an existing profile get no such folder.
- Typing in the sidebar selects the next entry that starts with the typed text.

### Changed

- The first start of this version upgrades the database; older versions of SS Writer cannot open it afterwards.
- A file on an unplugged drive or an offline share is reported as not available, not as deleted, and stays on the recent list.
- A new window opens a step beside the active one instead of always at the same place.
- An export finishes even when its window closes or the app quits.
- Muted text, links, callout titles and code colors have more contrast.
- The index of a workspace not opened for a month is removed. The setting "Largest folder index" is called "Workspace index limit".

### Fixed

- A maximized window showed two sets of minimize, restore and close buttons, and its topmost pixels acted as a resize edge. In a window that is not maximized, the right edge of the Close button resized the window instead of closing it.
- Opening a file could show the message "The file no longer exists" about another file, one from the last session. The tab of such a file is dropped without a message; a file you open yourself is still reported.

#### Window and appearance

- Full screen and Zen did not cover the whole monitor, and a full-screen window could be dragged by its title row.
- Double-click did not select a word.
- A drag of text, a tab, a splitter or a scroll bar got stuck when it left the window or another window took the mouse, and a cancelled press on Close could close the window later.
- Alt and F10 could swallow the next key, Alt with a letter could beep, and AltGr alone, Alt+click and Alt+wheel opened the File menu.
- With the theme set to Dark or Light, the title bar followed a theme change of Windows.
- With a bar docked at the top or left of the screen, the window moved a little on every start. A window stored on a disconnected monitor opened out of reach; it opens on the nearest one.
- After a graphics driver restart, new windows could not open, and a window whose graphics could not be rebuilt at once stayed blank until something else repainted it.
- An image that could not be drawn, or with a side over 16384 pixels, froze the window. The first is left out, the second shows as failed.
- High contrast themes made selected text, search matches, labels and the text of hovered or selected items hard to read.
- In a small window, menus, link suggestions and Quick Open ran over the edge, the B I U pill covered the Help menu, status bar items overlapped, banner text ran under its buttons, and the buttons of the Shortcuts page were cut off.
- Memory grew without limit while editing diagrams or browsing many images; closed windows and the images of an export stayed in memory.

#### Editor

- Chinese, Japanese and Korean input did not work in the find box, Quick Open and other text boxes of the window, and could land in the document behind them.
- With the keyboard in such a text box, Ctrl+Z, Ctrl+Y, Ctrl+Shift+Z, Ctrl+Shift+V and the Edit menu changed the document. Undo, redo, cut, copy, paste and Select all act on the text box.
- Text composed with an IME was invisible on empty list items, blank quote lines and in callout titles, some input methods did not replace the selected text, and some left the caret in front of the text they entered.
- Up and Down got stuck at headings and code blocks and could skip lines when the caret was scrolled out of view, End or a click behind a wrapped line put the caret on the next line, and Page Up, Page Down and jumps in long documents could leave the caret out of view.
- The caret ignored the blink rate set in Windows and blinked even with blinking turned off there.
- The caret could hide in a folded section. Folding moves it to the heading, and moving or typing into a fold unfolds it.
- Double-click on the last letter of a word could select the blank behind it, and a double-click on a checkbox also toggled the task that took its place.
- Without word wrap, long lines did not scroll to their end in a wide window, could lose their right part, and did not scroll when a selection was dragged past the side.
- Ctrl+wheel on a touchpad or a high-resolution wheel zoomed a full step at every tiny movement.
- Spell check skipped lists, quotes, callouts, footnotes and tables, and changed spell-check languages applied only after a restart.
- Numbered lists were renumbered at every keystroke. Nested content left its item when the number got wider, when the type or level of the list changed, or when a completed task moved.
- Enter did not continue a list after trailing spaces and added a `>` in code. Pasting after a line that starts with a number indented the text, and turning a quote in a list into a callout split the list item.
- List, heading and quote commands broke code, tables, math and HTML inside list items and quotes, and "Numbered list" counted on across a code block or table between two lists.
- Pressing a format shortcut twice added more empty markers instead of removing them, and editing a link damaged brackets, backslashes and `&` in it.
- Undoing Ctrl+Backspace or Ctrl+Delete selected the word instead of restoring the caret.
- The selection toolbar stayed after the arrow keys, Delete or Backspace and could come back with an old menu open, and Tab did nothing in the link popup.
- With display scaling above 100 %, the caret that shows where dragged text will land was drawn in the wrong place. The pointer promised a copy over the title bar, the panes and a read-only document, where text cannot be dropped. Text dropped on the find bar, Quick Open, the export dialog or another popup landed in the document behind it.
- After a command from the palette, typing did not go to the document.
- Files full of brackets, stars or backticks opened and edited with long pauses; selecting in a very long paragraph, typing in very long lists, and scrolling long lists and tables were slow.

#### Markdown elements

- Attachment chips never appeared. A link that stands alone in its paragraph and names a local file that is not a picture shows the icon, name, type, size and date of the file.
- Resting the pointer on a footnote reference did not show the note, and text between two superscripts or footnote marks was drawn twice.
- Extremely nested text crashed the app. Markers nested deeper than 100 levels are text.
- A formula with endless macros or invalid commands hung or crashed the app, and an oversized Mermaid diagram could use up the memory. The formula shows an error, the diagram the "Unsupported diagram" note.
- Links and images with an encoded path (`my%20file.md`) did not open, and `<img src="..\_img\a.png">` did not find its file.
- `[[note\|alias]]` and `![x\|300](p)` did not work in tables, and a backslash before an escaped pipe, as in the code `` `a\\|b` ``, split the cell in two.
- Links to headings with special characters did not resolve, and `[[` opened its completion in code and plain text.
- Reference links did not match labels in every script regardless of case, and links with very long labels broke while typing.
- `|::--|` made a table, and a lower-case `<![cdata[` an HTML block.
- A web image that two open documents loaded at once failed in one of them.

#### Files and saving

- A document could make Windows send sign-in data to a foreign network share just by naming a picture on it. Pictures and linked files on other shares are not read any more, and exported or copied HTML does not contain the addresses of such pictures.
- Saving overwrote a change another program had made a moment before, and a change made right after a save, right before a rename or inside an open TextBundle was missed. Save as onto the document's own file did the same. The file is compared before every save, also when a tab closes; the conflict banner asks what to do.
- When another program saved through a backup copy or by replacing the file, the document followed the backup, missed the change or showed a false error. A file renamed twice quickly lost its tab.
- The text in view jumped when another program changed the open file above it.
- Autosave stayed off after a deleted or changed file was back as it was, and changes went unnoticed after a network share had been away.
- After a crash, the newest text of an unsaved document could be lost while the recovery offer was open; so could unsaved text that could not be stored on exit, and earlier recovery copies while their list was locked. A recovered document whose file was gone lost its encoding and line endings.
- Save as lost the pictures of a document saved as Word, OpenDocument or RTF in another folder, and those of a TextBundle saved in another format. After Save as to another folder, the editor still looked for pictures in the old one. A Word, OpenDocument, RTF or TextPack document saved as text could replace a picture of another document; its pictures get a folder of their own then. A Word or OpenDocument file with pictures could not be saved as TextBundle or TextPack. `data.json` was offered as `data.json.md`.
- Files with very long paths or names, or with damaged characters in their name, could not be opened or saved.
- Files whose names differ only in letters like ı/i or ß/ss shared version history, recent entries and links. Names are compared exactly as Windows does.
- Moving a folder to another drive lost files when the connection broke while it was read, or when another program added or changed files meanwhile. A folder that became a link during the move was followed, which could copy or delete files outside of the moved folder.
- Deleting where there is no Recycle Bin deleted for good without a question; Windows asks first.
- Saving a file with mixed line endings gave every line the same one without a word; the import banner says so.
- Damaged or hostile documents could use up the memory or crash the import. Script links in imported documents are dropped.
- Word import lost or changed list numbers, table cells, linked pictures, notes and code, and equations lost binomials, unusual operators, accents and absolute values. Old `.doc` files showed wrong characters and list numbers.
- OpenDocument import lost numbered paragraphs and text in controls, and mixed a list in a text box inside a list item into the list around it. RTF files lost list numbers, highlights, code, picture descriptions and footnotes when opened and saved.
- After a Word import, links to headings with a picture or an equation led nowhere. After an OpenDocument import, links to headings in a text box became plain text. After both, a link could lead to the wrong one of several headings with the same title.
- Some TextPacks, made on a Mac or listing a file twice, could not be saved, saving a TextPack dropped the data and files of other applications in it, and a TextBundle written over an existing one kept its old text file. Saving a TextPack as text failed when a picture in it had a name Windows does not allow; such a picture gets a valid name.

#### Workspace, tabs and search

- Files dragged from Explorer onto a sidebar folder were opened instead of copied or moved, and dragging from the sidebar into the text (a link) or to Explorer (a copy) did nothing.
- A folder dropped on the window opens as a workspace, and the sidebar follows the workspace of the active tab.
- Ctrl+N in a workspace opened an unsaved document and ignored the "New file location" setting; it creates `Untitled.md` there and starts the rename.
- A new name typed in the sidebar was not saved after a click into the text or a switch to another window. Renaming a file dropped the heading part of some links, the recent list kept the old name, and renaming a large folder froze the window.
- Renaming or moving a file onto the name of an open document whose own file was deleted let one overwrite the other; it is refused. Open documents did not follow a renamed folder when another program had changed the case of its name.
- The sidebar showed the wrong kind when a folder replaced a file or the reverse, dropping a file on its own folder could rename it, and reserved names such as `COM¹` were accepted.
- A tab dropped on the tab row of another window did not move there, and a tab moved to another window lost its read-only state, word wrap, typewriter and focus mode.
- A dragged tab could not reach tabs scrolled out of view and was torn out in the middle of the drag, resizing the window could hide the active tab, cut-off titles had no tooltip, and the new-tab button ignored the keyboard.
- Closing a background tab switched to another tab, the tab menu switched to the clicked tab, and Cancel did not stop "Close other tabs".
- Closing a window forgot the caret and scroll position of its files. A OneDrive file could not be opened again when its window had closed during the download, and the recovery offer disappeared with its window.
- Tab did not reach the buttons of the find bar, the find box had no width in a narrow window, and Find offered to replace in a read-only document.
- Find next got stuck on empty matches such as `^`, Ctrl+H replaced a regular expression with its match, and Whole word refused commented regular expressions.
- Search in folder did not end in a window without a workspace, never matched `^` and `$` at Windows line ends, downloaded cloud-only files, and took clicks while it was hidden. A match far into a long line was out of sight, and a click opened the start of the line.
- A search result or wikilink that did not open moved the caret in another document, and result lists jumped back after they were scrolled and ignored small touchpad steps.
- Backlinks missed Windows-1254 and UTF-16 files and files that were locked during indexing, and an offline share emptied its index.
- Quick Open walked the whole folder every time, large ignored folders and the deletion of many files slowed the app down, and quitting waited for a running index.
- Closing a window ended the first index run it had started, and the index ignored its file limit and "Show hidden items".

#### Inspector and version history

- The inspector and the version history showed UTC instead of local time, and the inspector did not refresh after a save, an encoding change or "Render as Markdown".
- Page Up and Page Down did nothing on the Info tab, and a click in the inspector gave the keyboard to none of its controls.
- Very large changes opened and scrolled slowly in the version history, and the keyboard could not scroll them.
- While the version history was open, shortcuts, menu items and text dropped on it changed the document hidden under it, and the keys did nothing in the sidebar and the other panes. Commands that change the text are disabled until it closes, and dropped text is refused.

#### Copy, export and print

- PDF, image and print output showed empty boxes for Chinese, Japanese, Korean, Thai and emoji text.
- A damaged or misnamed image, a very long link or a very large rotated photo made an export or a printout fail, and tall images were cut off.
- Exports changed quotes, dots and numbers (`26\.` became a list), and code was hard to read with black text and on dark pages.
- Word and OpenDocument export lost links, pictures, code and tables in footnotes, and described a picture by the Markdown source of its alternative text.
- A picture written as an HTML tag on its own line was exported to RTF as its source, and left its quote, list item or footnote in Word, OpenDocument and RTF.
- Links to headings did not work in exported HTML and across ePub chapters, and ePub files referred to missing files.
- Mermaid diagrams could carry scripts into exported HTML.
- Markdown export could overwrite a file of another document in `attachments`; it uses `attachments-2`. Markdown and TextBundle export left out pictures of `<img>` tags without quotes.
- SS Writer never ended after quitting while a drive or network share did not answer, for example to an export or a picture. It gives an export up after 5 minutes and says so, and other work after 2 seconds.
- Share sent the old file when saving the changes failed or was cancelled.
- Pasting from some applications did not work, pasted HTML lost table captions, code lines and list numbers, and some pasted screenshots were shifted by three pixels.

#### Settings and shortcuts

- "Sync file name with first heading" and "Sidebar font size" did nothing. Sidebar names use the size of the setting, 13 by default instead of 14.
- View → Status bar and Formatting pill changed one window until it closed. They switch the setting, in every window.
- Settings were reset when another program held `settings.json` at startup; a file that stays unreadable is kept as `settings.json.bak`. A size outside the allowed range uses the nearest valid value, and Settings no longer accepts zoom values the editor cannot show.
- Keys needed for typing, such as B, Space or a held Enter, could be assigned as shortcuts. A shortcut needs Ctrl, Alt or Win, except F1 to F24 without F10, which opens the menu.
- A drop-down at the end of a settings page could not be scrolled into view, and changing the language moved the keyboard away from the control in use.

#### Windows integration and distribution

- SS Writer did not start on a PC without the Visual C++ runtime.
- Narrator and other screen readers could not read, select or scroll the document text or tell that it is read-only. They could not use the find bar, open a result in Quick Open, or use dialogs, popups, drop-downs, the version history and most controls of the side panes, and announced hidden panes.
- F6 and a click did not give the keyboard to the sidebar tree, and Tab did not move between the controls of a pane.
- Explorer preview: double-click selects a word, a drag ends when another window takes the mouse and the next one can leave the pane again, the Copy button works, the wheel follows the "one screen at a time" setting, unused keys go back to Explorer, and closing a preview can no longer crash its host.
- The Jump List lacked recent folders, and the bar of an update download did not move.
- The database was not closed at exit, which left a `state.db-wal` file as large as the database.
- The third-party notices name the license of every component.

## [0.1.8] - 2026-10-25

### Fixed

- Every keystroke recounted the words of the whole document for the status bar, which slowed typing in long documents. The word count follows the text at most twice a second and catches up when typing pauses.
- When the workspace index held as many files as its limit allows, a file renamed or moved inside the workspace dropped out of the index (search, links and backlinks lost it) until the workspace was indexed again: the removal of the old name did not free its place.

## [0.1.7] - 2026-10-25

### Changed

- The files one action could not open (the startup session, a launch from Explorer or the Jump List, File → Open, a drop, the sidebar) are named in one message with the reason for each, instead of one nameless "The file no longer exists." box per file. A word-processor import or a OneDrive download that fails is named the same way (together with the others that fail in the same turn).
- The folder of an open document is watched without its subfolders, and a folder that cannot be watched (an offline share) is tried again after 30 s instead of several times a second. An unreachable network share counts as a changed file, not a deleted one.
- With autosave on, a document autosave cannot write (untitled, imported from Word, ODT, RTF or DOC, read-only, changed or deleted on disk, decoded with losses) shows the dirty dot.
- The encoding menus list Turkish once; ISO-8859-9 was a second name for Windows-1254.
- The "Syntax highlighting" setting is labeled "Color code blocks and plain-text files", which is what it switches.
- README and the website no longer offer `winget install isolmaz.SSWriter`: the package is not in the winget community repository. The winget manifests attached to every release install it from a local folder.

### Fixed

- Opening a file that a restored session already showed added a second tab for it, and every later start from Explorer added another; once the file moved or was deleted, each copy reported "The file no longer exists." at startup. A launched file the window shows already now activates its tab, and duplicate tabs stored by earlier versions are restored once. The files of the restored tabs are resolved on disk once per start, not once per launched file (an offline share costs a timeout per access).
- A deleted file stayed on the recent list and in the Jump List, and opening it from there failed every time. A file that no longer exists is taken off both, also when it was opened as an import or a OneDrive placeholder.
- A document that could not be read again after an external change (locked by a sync client, share offline) was reported again every time the window was activated, including when the error box itself closed; the same failure from the file watcher was not reported at all. Each is reported once until the file reads again.
- A recent-list entry that could not be written made an open fail although the file had been read.
- Typing paused for up to 1.5 s at every autosave while another program (antivirus, OneDrive, the indexer) held the file: the save slept between its retries on the interface thread. Autosave now retries on its clock without blocking and reports once. Saving on a tab switch or when the window is deactivated (Alt+Tab, a message box) does not wait either: a file another program holds stays unsaved until the autosave timer writes it.
- The editor waited up to 5 s for the database while a workspace was indexed: indexing held the write lock while it read and parsed every file. Files are read and parsed first and written in short transactions; a changed file beyond the limit on indexed files is not read at all.
- A burst of file events (a branch switch, an unzip, a package install) was classified in quadratic time on the interface thread.
- Inserting or deleting a line break in a large plain-text or source file rescanned the syntax colors of every line below it.
- Every mouse move over the editor repainted it and restarted the caret blink; the find bar searched the whole document on tab switches while hidden and copied its matches at every repaint; relisting a large sidebar folder was quadratic.
- Zooming or changing an editor setting in a long document jumped to different text; it now keeps the text at the top of the view.
- Text composed with an IME on a blank Markdown line was invisible until committed.
- Find highlights stayed on a tab that was left while the find bar was open.
- With autosave on, closing an untitled tab with text, an edited imported document or a document whose file was deleted discarded the changes without asking. Such documents are asked about (Save, Don't save, Cancel); untitled buffers the restored session keeps are not asked about when the app quits.
- With autosave off, Exit did not ask about unsaved changes of a document shown in more than one tab or window, and discarded them.
- A failed autosave was reported again at every pause and on every tab switch, and kept the tab and the app from closing until its cause was fixed. It is reported once, and closing asks what to do with the changes.
- A clean exit deleted the crash-recovery offer of the previous run when it had not been answered yet; a document closed without saving could come back as a recovered document after a later crash; the recovery copies of two crashed runs could overwrite each other.
- Deactivating a window did not save its documents (spec §4.3).
- Moving a folder that contains a directory junction or symbolic link to another drive deleted the files the link pointed to, and copying such a folder copied them; a link that points to its own folder recursed until the path was too long. Links are removed or left out, never followed.
- When a replace failed after losing the original file and the fallback move failed too, the temp file with the new content was deleted. It is kept and named in the error.
- Exporting a document whose footnote refers to itself (or two footnotes that refer to each other) to DOCX overflowed the stack and closed the app. A reference inside a footnote is written as text, as ODT does; DOCX and ODT also use the first of two definitions of a label, like the editor.
- Imported tables of DOCX, RTF, DOC and pasted HTML had no size limit, so a small file could exhaust memory; they are cut to 4096 columns and one million cells per document, as ODT tables are, and the loss is reported. A DOC with an unbounded number of formatting runs and a `.textpack` with more than 10 000 entries are refused, and reading a textpack no longer takes quadratic time.
- A Mermaid `click` link with a `javascript:`, `data:` or other scripting scheme stayed live in exported HTML, ePub and SVG files; only http, https, mailto and relative links are kept.
- Control characters and U+FFFE/U+FFFF made exported ePub chapters invalid XML; they are left out of HTML and ePub text.
- Pictures imported from DOCX and ODT kept the extension of their archive part name, so a part named `x.exe` was written next to the document as an `.exe`. Only image extensions are kept; others become `.bin`.
- Deleting the paragraph between two ordered lists merged them without renumbering the second one.
- Heading and other block commands treated `2. ` at the start of a paragraph continuation line as a list marker.
- Find next, Find previous and Replace collected every match of the document to pick one; they now search from the caret.
- Shutting down, restarting or signing out of Windows with SS Writer open lost unsaved changes and left the previous session to be restored: the end of the session was not handled. Autosave now writes what it can, the session is stored, and the unsaved text of the other files is offered by the recovery banner at the next start; so is the text of the untitled buffers when "On startup" does not restore the session or the session could not be stored. This also works while a dialog is open, and runs once however many windows are open; a session that goes on after it ended (an installer asking the application to close) is handled again when it ends for good. A settings change still waiting for its write is written last, and a failure is logged instead of shown.
- When the session could not be stored at exit (the database refused the write), the recovery copies of the run were deleted anyway, and the text of untitled buffers was lost with them. They stay, and the next start offers them. A quit that cannot store the session also keeps the text of the untitled buffers it did not ask about there.
- Message boxes and file dialogs had no owner window, so the window behind them kept taking clicks and file drops, and closing a box re-activated the window and could show the same error again. They belong to the active window and are modal.
- After switching tabs, an IME, dictation or the emoji panel kept working on the text of the previous tab; a composition in progress is ended without inserting it anywhere.
- Moving a maximized or snapped window to a monitor with the same resolution and a different scale kept the old DPI.
- Once any UI Automation client had looked at the window, every repaint compared the whole accessibility tree, also after the client had gone.
- When the graphics device could not be rebuilt after a device loss the window stayed blank for good; rebuilding is tried again on later paints.

## [0.1.6] - 2026-10-13

### Added

- Edit → Format document indents a JSON, XML or HTML file with the indent of the new "Format indent" setting (2 spaces, 4 spaces, Tab). It changes whitespace only: every token is copied byte for byte, so numbers, escapes, comments, duplicate keys and key order survive, and `pre`, `textarea`, `script`, `style`, CDATA, declarations and mixed content stay verbatim. Malformed markup is refused with its reason and byte offset instead of being rewritten. The command has no shortcut, because no default shortcut may use Ctrl+Alt.
- The language of a plain document is found by its name (`Dockerfile`, `.bashrc`, `.zshrc`, …), its extension, a `#!` line or an `<?xml`/`<!DOCTYPE html>` first line. The status bar names it and its menu offers Automatic, Plain text and every known language; the choice is kept per file, beats detection, and Automatic gives detection back.
- Plain-text documents are colored in the language their extension names: Rust, C, C++, C#, Java, JavaScript, TypeScript, JSON, Python, Go, Bash, PowerShell, HTML, XML, CSS, SQL, YAML, TOML, Markdown and diffs. The palette is quieter than the one of fenced code blocks — comments, strings and keywords — so a file still reads as text. Inside an HTML file `<style>` is colored as CSS and `<script>` as JavaScript or JSON (its `type` decides), and the end tag closes the body wherever it appears, as a browser does. The existing "Syntax highlighting" setting turns it off.
- Every file whose content is text opens, whatever it is called: `Dockerfile`, `.gitignore`, `.kt`, a file without an extension. A file is text when it starts with a byte order mark, holds no `0x00` byte in its first 8192 bytes, or is UTF-16 or UTF-32 without a mark; a binary file is refused with "This file is not a text file" instead of being shown as mojibake. Clicking such a file in the sidebar, Quick Open, a folder search or "Open in new window" still hands it to its default app, and no empty window is left behind.
- The installer registers SS Writer as an application (`Applications\SSWriter.exe`) and lists it under `*\OpenWithProgids`, so Windows offers it in "Open with" for any file, with `.json`, `.csv`, `.log`, `.xml`, `.html`, `.css`, `.js`, `.yml` and `.py` naming it directly. No default association is taken.

### Changed

- The sidebar dimmed every file that was not Markdown, which said "you cannot work with this" about files SS Writer now opens and colors. A dimmed name means one thing: the file opens in another app (pictures, archives, executables and libraries, audio and video, fonts, databases, spreadsheets and presentations, ePub, shortcuts). Everything the editor opens is drawn at full strength with a prose or a code glyph.

### Fixed

- Exporting a plain-text document read its text as Markdown, so a `.json` or `.html` file lost its `#`, `*` and `|` characters to headings, emphasis and tables in PDF, HTML, DOCX, ODT, RTF and ePub. A plain document is now exported verbatim: as its own text for TXT, Markdown with attachments and TextBundle, inside a code block for every other format. Printing takes the same path, so a printout matches the PDF export.
- The table formatter re-aligned pipe characters in plain-text and Mermaid documents when the caret left the line. It now runs only in Markdown documents.

## [0.1.5] - 2026-10-13

### Fixed

- Unsaved text of an untitled document was lost when SS Writer was closed: the session remembered the tab, but the text was written after the windows had been closed, and a closed window drops its documents, so the next start found a tab without a buffer and dropped it. The text is now stored while the tabs are still open.
- The update left the copy of the application it installed from (about 60 MB) in the temp folder, because the updater cannot delete itself while it runs. The next start removes it.

## [0.1.4] - 2026-10-13

### Fixed

- The mouse pointer kept the shape of the surface it came from until it moved again. Windows asks a window which cursor to show before it delivers the move that decides it, so the shape chosen while handling that move only reached the screen with the next move: a pointer that jumps (a shortcut that opens a window below it, a window that opens under a resting pointer, remote control) showed the wrong shape until it was moved.

## [0.1.3] - 2026-10-13

### Added

- The update banner downloads the new version itself: Download fetches the release's installer while a bar in the banner shows how far it got, checks it against the release's `SHA256SUMS.txt`, and then offers "Restart and install", which closes SS Writer, installs the package and opens the new version. A package that does not match its checksum is deleted and the reason is shown. A portable copy still gets the release page.
- Tooltips: the buttons that are only an icon name themselves after the pointer rests on them — the selection toolbar, the B/I/U pill, the sidebar and inspector toggles, the sidebar header buttons, the find bar and the Encoding and Line-ending segments of the status bar.

### Fixed

- The mouse pointer kept the text cursor everywhere outside the text: over the title bar, tabs, the sidebar, the status bar, banners, buttons and dialogs. Every surface now asks for its own shape: a hand over anything clickable, the text cursor over text and text boxes, the arrow over everything else. In the editor the image and diagram bodies, dividers, a narrow table's margin and the empty area below the last block are no longer text either.
- B, I and U of the pill and the buttons of the selection toolbar did nothing: clicking them moved the keyboard focus out of the editor. The editor now keeps the focus and the selection, so the buttons do what their shortcuts do.
- In a plain-text document (`.txt`) the formatting buttons wrote nothing because Markdown markers do not belong there, but the UI still offered them: the pill is now disabled and the selection toolbar does not appear. "Render as Markdown" turns both on again.
- Clicking a control in the Settings window (and in the export dialog and the history panel) did not give it the keyboard, so the editor font, font size and line height could not be typed and the shortcut filter stayed empty unless the control was reached with Tab. A click now focuses the control, and the settings reach every open tab of every window at once.
- An open drop-down in the Settings window and in the export dialog was painted behind the rows below it; open lists are now drawn above everything else.

### Removed

- A second, unused B/I/U pill implementation (`FormatPill` in the popups module) and the format-state scanning that only served it; the pill the window shows is the title bar's.

## [0.1.2] - 2026-10-12

### Fixed

- A test of the animation-frame idle sleep compared it against the refresh interval read a second time from DWM. DWM measures the rate, so the second reading differed by a fraction of a microsecond under load and the test failed at random. It now compares against the interval the application itself sleeps for (`UiApp::frame_interval`).

### Removed

- The test that opened exported DOCX and ODT files in a headless LibreOffice (`crates/ssw-convert/tests/office_libreoffice.rs`): it blocked the whole test run for minutes on machines where LibreOffice was installed. Nothing in the repository starts an office suite any more. What the exporters write stays covered by the package, schema-order and write → read round-trip tests, and opening the result in Word is a manual checklist item.

## [0.1.1] - 2026-10-12

### Fixed

- Starting SS Writer no longer opens an empty console window next to the editor.
- Underline on struck text (and strikethrough on underlined text) produced three tildes, which Markdown shows as plain tildes; the second command then kept adding tildes. The two styles now replace each other, as `~x~` and `~~x~~` cannot nest.
- Shift+Tab on a bullet nested in a numbered list (or a numbered item nested in a bullet list) left a marker of the wrong kind that split the list in three; the item now takes the marker of the list it joins. Tab in a list item that cannot be indented inserted a tab character into its text.
- Format → Quote with the caret in a callout removed the `>` of that line alone and left a broken callout; it now removes the whole callout (a title stays as a line of text).
- Typing in a large document no longer parses the whole text on every keystroke: the editor now uses the incremental parser, so a keystroke in a 60 000-line document costs milliseconds instead of a quarter of a second.
- The `[[` completion list shows the headings (`[[#`) and the workspace files as soon as they arrive instead of staying empty until the next keystroke.
- Edit → Insert date (F5), Format → Image and Format → Table did nothing. F5 inserts the long date of the Windows locale (escaped when it would start a numbered list; plain text files take it as it is), Image asks for picture files and inserts them like pasted files, Table inserts an empty two-column table with the caret in its first cell.
- The Copy button of a code block put nothing on the clipboard, clicking a footnote reference did not jump to its definition (also when the two spell the label in different case), and text dragged onto another tab of the window was dropped on the floor instead of moving (Ctrl: copying) to that tab; a read-only tab such as a Help page takes nothing, so the dragged text stays where it is.
- The sidebar commands (open, rename, duplicate, delete, reveal, copy path, new file and folder, collapse and expand all) were listed in the command palette and assignable to shortcuts but ran only from the sidebar's context menu; from the palette or a shortcut they now act on the selected entry (or the workspace). They are disabled without a workspace; the entry commands also without a selected entry or while the sidebar is hidden, and the open commands for a selected folder.
- Deleting, cutting or joining items of a numbered list (and typing a marker into one) renumbers the list, as Enter already did.
- Heading folding did nothing: the gutter chevron, View → Fold all / Unfold all, unfolding of search hits and the per-file fold state were not connected to the editor.
- The caret position, scroll position and folds of the tabs that were open when SS Writer closed were not remembered; restored tabs and reopened files started at the top. The scroll position was never restored at all.
- Ctrl+click follows links to Markdown, text and word-processor files and `mailto:` links, and a `#heading` suffix no longer stops a `.md` link from opening. Images and other files in the document's folder or below open with their default app; executable content (also behind a trailing dot, as in `setup.exe.`), files outside that folder (absolute paths, network shares, `..`) and links with other URI schemes (`file:`, `javascript:`) are ignored.

## [0.1.0] - 2026-10-10

First release.

### Added

#### Plain text

- Plain text mode: View → Word wrap for text files, which wrap long lines at the window edge by default; switched off, every line stays on one row and the view scrolls sideways (Shift+wheel, a horizontal wheel, the caret, UI Automation). View → Render as Markdown shows a text file as live Markdown (headings in the inspector, Markdown paste and copy) without changing how it is saved: file name, encoding, BOM and line endings stay. Both items are checkable, enabled only for plain text files, listed in the command palette and have no default shortcut (assignable in Settings → Shortcuts). Word wrap belongs to the tab and Render as Markdown to the document; neither is stored between sessions.

#### Window and appearance

- Native Windows 11 window with a custom title bar that holds the tabs, a Mica Alt backdrop (solid color when transparency effects are off, on battery saver or when the window is inactive), Snap Layouts on the maximize button and per-monitor DPI.
- Light and dark themes that follow the system live, with accent color System, Blue or custom, optional Mica, and high contrast support.
- Native popup menus: File, Edit, Format, View, Window and Help.
- Window menu with New window, Merge all windows (moves the tabs of every other window into the current one) and the tab commands.
- Status bar with line and column, word count, zoom, encoding and line endings; the encoding and line-ending segments are clickable.
- Inspector with a Contents tab (collapsible heading tree with H1 to H6 level filter) and an Info tab (words, characters, paragraphs, sentences, reading time, file information and backlinks; selection-aware).

#### Editor

- Live Markdown rendering: markers hide until the caret touches the element, heading badges (H1 to H6) with a level menu, and an "Auto-hide Markdown" setting.
- Smart typing: lists and tasks continue and renumber, Tab and Shift+Tab indent items, fences and math blocks close themselves, a pasted URL over a selection becomes a link, tasks toggle with a click or Ctrl+., completed tasks move to the end of their list, and F5 inserts the date.
- Smart paste: images become files in the attachment folder, copied files become embeds or attachment chips, Word, Google Docs and browser HTML convert to Markdown, VS Code text stays plain, and Ctrl+Shift+V always pastes plain text.
- Selection and navigation: Unicode word boundaries, double- and triple-click, drag and drop (also onto other tabs), Ctrl+click opens a link, and full keyboard navigation.
- Operation-based undo and redo in which typing groups naturally and undo restores the selection.
- Spell check with the Windows spell checker: squiggles, suggestions, Add to dictionary and Ignore; code, URLs, math and front matter are skipped.
- Typewriter mode with a configurable position and dead zone, focus mode, full screen, zen mode and app-wide zoom.
- Heading folding from the gutter chevron; fold state is stored per file, never in the document.
- B I U formatting pill and a selection toolbar with headings, lists, highlight colors, links, tables, images and more.

#### Markdown elements

- Headings, emphasis, underline, strikethrough, highlights (plain and colored), inline code, bulleted, numbered and task lists, quotes, callouts (note, tip, important, warning, caution), fenced code blocks with a language label, a Copy button and optional syntax highlighting, dividers, front matter, page breaks, footnotes with hover preview, and raw HTML shown as dimmed text.
- Math (`$x$` and `$$…$$`) drawn as vectors through Typst and MiTeX, also inside tables.
- Mermaid diagrams in fenced `mermaid` blocks, drawn as vectors and exportable as PNG or SVG; diagram types the renderer cannot draw correctly fall back to the source with an "Unsupported diagram" note.
- Tables edited in place: Tab, Shift+Tab and Enter navigation, a cell context menu (rows, columns, alignment), Copy table as Markdown, CSV or HTML, Edit as raw Markdown, and automatic pipe alignment when the caret leaves the table.
- Links (inline, reference and autolinks) and wikilinks (`[[target]]`, aliases, headings) with fuzzy completion, creation of missing targets inside the workspace, link updates when a file is renamed or moved, and backlinks in the inspector.
- Images (PNG, JPEG, GIF, BMP, TIFF, WebP, ICO, HEIC when the codec is installed, and SVG) with resize handles; remote `https` images with a disk cache and safe defaults; attachment chips for other files; configurable attachment folders and naming template.

#### Files and formats

- Open and save Markdown (`.md`, `.markdown`, `.mdx`), plain text and other text files, Mermaid (`.mmd`), TextBundle (`.textbundle`, `.textpack`), DOCX, ODT and RTF; import legacy Word `.doc` files. Every import reports what could not be represented in a banner with a details list; imported documents can be saved back to their original format (except `.doc`).
- Document kinds by file type: live Markdown, plain text mode for text files (every line shown as written, nothing rendered) and Mermaid source with a live diagram for `.mmd` files.
- Encoding detection (BOM, UTF-16/32, UTF-8, legacy code pages) with encoding, BOM and line endings preserved on save; status bar menus to reopen a file with another encoding, to save with another encoding and to save with LF, CRLF or CR.
- Autosave (on by default, one second after typing stops), atomic writes with retries on sharing violations, read-only handling, external change detection with diff-based reload and a conflict banner (Keep mine, Load theirs, Compare), and OneDrive placeholders that indexing never hydrates.
- New and untitled documents: Ctrl+N in a workspace creates `Untitled.md` with inline rename; without a workspace the unsaved buffer stays in the session with a periodic backup. Opening a file replaces an Untitled tab that was never used instead of adding a new tab.
- Version history: deduplicated snapshots with a panel to list, diff and restore, kept for 30 days by default.
- Crash recovery: emergency save of unsaved documents, an offer to recover them at the next launch, a local rolling log and no telemetry.

#### Workspace, tabs and search

- Workspace sidebar: live file tree, sorting and filters, context menu (open, rename, duplicate, delete to the Recycle Bin, reveal in Explorer, copy path and more), drag and drop, and a background index that respects `.gitignore`.
- Tabs that reorder, move between windows and show a dirty dot when autosave is off, documents shared between tabs and windows, single-instance behavior, closed-tab reopening and session restore (windows, tabs, workspaces, caret, scroll and folds).
- Find and replace with Match case, Whole word and Regex options, replace all as one undo step, go to line, fuzzy Quick Open for files and headings, and search in folder.
- Command palette that lists every command with its shortcut; commands that do not apply to the active document are shown disabled and do not run.

#### Copy, export and print

- Copy as plain text, Markdown, rich text or HTML; copied Markdown pastes back exactly into SS Writer; Share through the system share sheet.
- Export to PDF, PNG, JPG, HTML (single file), ePub, DOCX, ODT, RTF, TXT, Markdown with attachments and TextBundle, with page size, margins, base font size, page numbers, black text, light theme and title options, and taskbar progress for long exports.
- Printing through the system print dialog.

#### Settings and shortcuts

- Settings window (Ctrl+,) with General, Appearance, Editor, Sidebar, Attachments, Export, Shortcuts and Advanced pages, backed by a human-editable `settings.json`.
- Default apps… button in Settings > General that opens the Windows page for choosing the app that opens Markdown and text files.
- Complete default keymap without Ctrl+Alt bindings, every command rebindable, conflicts flagged, and a Help > Keyboard shortcuts document.

#### Windows integration and distribution

- Per-user MSI installer (no administrator rights) that adds Open with entries for Markdown, Mermaid, text, TextBundle, DOCX, DOC, ODT and RTF files, an Open with SS Writer folder verb and an Explorer preview pane for `.md`, `.markdown` and `.mmd`.
- Portable zip with an empty `portable` file that keeps settings and data next to the executable.
- Winget package `isolmaz.SSWriter`.
- Weekly update check against the GitHub releases of this repository: notification only, and it can be turned off in Settings > General.
- Jump List with recent files and folders and New window; touch and pen input, DirectManipulation scrolling, text services (IME, dictation, emoji panel) and UI Automation for every control.

### Known issues

- Scrolling very large documents (60 000 lines) at high speed does not yet keep up with a 144 Hz display: in the stress test a frame takes about 16 ms instead of 7 ms. See [docs/performance.md](docs/performance.md#known-issues).

[Unreleased]: https://github.com/isolmaz/ss-writer/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/isolmaz/ss-writer/compare/v0.1.8...v0.2.0
[0.1.8]: https://github.com/isolmaz/ss-writer/compare/v0.1.7...v0.1.8
[0.1.7]: https://github.com/isolmaz/ss-writer/compare/v0.1.6...v0.1.7
[0.1.6]: https://github.com/isolmaz/ss-writer/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/isolmaz/ss-writer/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/isolmaz/ss-writer/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/isolmaz/ss-writer/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/isolmaz/ss-writer/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/isolmaz/ss-writer/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/isolmaz/ss-writer/releases/tag/v0.1.0
