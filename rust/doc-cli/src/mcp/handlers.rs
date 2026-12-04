//! What each MCP tool actually does.
//!
//! Every handler takes the tool's arguments and returns MCP `content` items. They are pure
//! functions of the arguments plus the filesystem, with no session or cursor state, so an
//! agent can call them in any order and a dropped connection loses nothing.

use std::path::{Path, PathBuf};

use doc_core::format::parse;
use doc_core::model::Document;
use doc_core::render::{html, outline, section, text, HtmlOptions, TextOptions, Theme};
use doc_run::{run_document, RunOptions};
use doc_shot::base64::encode as base64;
use doc_shot::play::{PlayFrame, PlayOptions};
use doc_shot::{capture_pages, ShotOptions};
use serde_json::{json, Value};

use crate::workspace;

/// Default number of search results returned.
const DEFAULT_SEARCH_LIMIT: usize = 20;

/// Most frames one `dx_play` answer carries. A play that captured more is thinned to
/// this budget — action frames kept first — and the answer says so.
const PLAY_FRAME_BUDGET: usize = 12;

/// One tool call's outcome: the content items to return.
pub type ToolResult = Result<Vec<Value>, String>;

/// Dispatch a tool call by name.
pub fn call(name: &str, args: &Value, root: &Path) -> ToolResult {
    match name {
        "dx_read" => read(args, root),
        "dx_play" => play_frames(args, root),
        "dx_source" => source(args, root),
        "dx_outline" => outline_of(args, root),
        "dx_list" => list(args, root),
        "dx_search" => search(args, root),
        "dx_coverage" => coverage(args, root),
        "dx_index" => index(args, root),
        "dx_render" => render(args, root),
        "dx_write" => write(args, root),
        "dx_edit" => edit(args, root),
        "dx_board" => board(args, root),
        "dx_append" => append(args, root),
        "dx_check" => check(args, root),
        "dx_report" => report(args, root),
        "dx_run" => run(args, root),
        "dx_sync" => sync(args, root),
        "dx_live" => live(args, root),
        other => Err(format!("unknown tool: {other}")),
    }
}

/// Refresh a document's recorded output before a read, so the page shows live results.
///
/// This is the agent read's HMR: a plain run — no approval, no force — executes exactly
/// the blocks whose code this machine already approved but whose recorded output went
/// stale (editing code, or a file it declares with `reads=`, changes the fingerprint),
/// folds the fresh output in, and skips everything current. Unreviewed code still never
/// runs on a read — it stays blocked, and the returned note says so instead of the page
/// silently showing old output. A refresh that cannot run degrades to a note; it never
/// fails the read.
///
/// Returns the note to show the reader, or `None` when there was nothing to say.
fn refresh_outputs(args: &Value, root: &Path, cache_root: &Path) -> Option<String> {
    let path = path_arg(args, root).ok()?;
    let source = workspace::read(&path).ok()?;

    let report = match run_document(
        &source,
        &RunOptions {
            document_dir: workspace::document_dir(&path),
            cache_root: cache_root.to_path_buf(),
            trigger: doc_run::Trigger::Read,
            ..RunOptions::default()
        },
        &workspace::resolver_for(&path),
    ) {
        Ok(report) => report,
        Err(reason) => return Some(format!("Output not refreshed: {reason}")),
    };

    if report.changed {
        if let Err(reason) = workspace::save_run_result(&path, &source, &report.source) {
            return Some(format!("Refreshed output could not be saved: {reason}"));
        }
    }

    let refreshed: Vec<&str> = report
        .runs
        .iter()
        .filter(|run| run.status == "ok" || run.status == "error" || run.status == "interrupted")
        .map(|run| run.id.as_str())
        .collect();
    let blocked = report
        .runs
        .iter()
        .filter(|run| run.status == "blocked")
        .count();

    let mut note = String::new();
    if !refreshed.is_empty() {
        note.push_str(&format!(
            "Refreshed stale output of approved block(s): {}.",
            refreshed.join(", ")
        ));
    }
    if blocked > 0 {
        if !note.is_empty() {
            note.push(' ');
        }
        note.push_str(&format!(
            "{blocked} runnable block(s) changed since approval and await review — their \
             recorded output is stale. Call dx_run with review=true, then approve=true."
        ));
    }
    (!note.is_empty()).then_some(note)
}

/// `dx_read` — the document as the pages of its rendered page, in order.
///
/// Reading a document means *looking* at it. A `.dx` document renders to a page, and what
/// is on that page — a table's alignment, a chart a code block drew, where the eye lands —
/// is in the rendering, not in the source. So a read returns pictures: one per page, each
/// labelled with the block ids on it so the reader can come back for one part
/// (`section`) instead of the next picture.
///
/// A machine with no browser still gets the document, as Markdown. That is a degraded
/// read, not a failure, and it says so.
fn read(args: &Value, root: &Path) -> ToolResult {
    read_in(args, root, &RunOptions::default().cache_root)
}

/// The body of [`read`], with the run cache — the approval ledger included — stated
/// rather than defaulted, so the suite's refreshes never touch the developer's real one.
fn read_in(args: &Value, root: &Path, cache_root: &Path) -> ToolResult {
    let note = if boolean_or(args, "refresh", true) {
        refresh_outputs(args, root, cache_root)
    } else {
        None
    };
    let document = selected(args, root)?;
    let path = string(args, "path").unwrap_or("document");
    // Pages sized for the reader this tool serves: a vision model. `for_reading` keeps
    // every page under the limits past which ingestion would downscale it, so the image
    // the model sees is the image this process delivered, pixel for pixel — and each of
    // those pixels is averaged down from a denser rasterization, so fine ink survives
    // the budget as gray instead of vanishing.
    let options = ShotOptions {
        theme: Theme::parse(string(args, "theme").unwrap_or("auto")),
        ..ShotOptions::for_reading(number(args, "width"))
    };

    let mut content: Vec<Value> = note.as_deref().map(text_content).into_iter().collect();

    if let Some(id) = string(args, "block") {
        content.extend(read_block(&document, id, path, &options)?);
        return Ok(content);
    }

    let pages = match capture_pages(&document, &options) {
        Ok(pages) if !pages.is_empty() => pages,
        // No browser, or nothing captured: the reader still gets the document, as text.
        Ok(_) => {
            content.push(text_content(&fallback_text(&document, "captured no pages")));
            return Ok(content);
        }
        Err(reason) => {
            content.push(text_content(&fallback_text(&document, &reason)));
            return Ok(content);
        }
    };

    let total = pages[0].total;
    content.push(text_content(&opening_line(path, &pages, total)));
    for page in &pages {
        content.push(text_content(&format!(
            "Page {} of {total}{}",
            page.number,
            if page.blocks.is_empty() {
                String::new()
            } else {
                format!(" — blocks: {}", page.blocks.join(", "))
            }
        )));
        content.push(json!({
            "type": "image",
            "data": base64(&page.shot.png),
            "mimeType": "image/png"
        }));
    }
    Ok(content)
}

/// `dx_read` with `block`: one image of one block — a board at its natural size, a node's
/// block exactly as the page (or its board box) carries it.
fn read_block(
    document: &doc_core::model::Document,
    id: &str,
    path: &str,
    options: &ShotOptions,
) -> ToolResult {
    match doc_shot::capture_block(document, id, options) {
        Ok(shot) => Ok(vec![
            text_content(&format!(
                "{path} — block `{id}` ({}x{} px)",
                shot.width, shot.height
            )),
            json!({
                "type": "image",
                "data": base64(&shot.png),
                "mimeType": "image/png"
            }),
        ]),
        Err(reason) => Ok(vec![text_content(&fallback_text(document, &reason))]),
    }
}

/// The line that opens a read: what was rendered, and what to do about what was not.
fn opening_line(path: &str, pages: &[doc_shot::Page], total: usize) -> String {
    let shown = pages.len();
    if shown < total {
        return format!(
            "{path} — pages 1–{shown} of {total}. The rest was not rendered: call dx_read \
             again with `section` set to a block id from dx_outline to read further, which \
             is cheaper and sharper than paging through the whole document."
        );
    }
    format!("{path} — {total} page(s), rendered whole.")
}

/// The Markdown a read falls back to, saying plainly that this is not the page.
fn fallback_text(document: &Document, reason: &str) -> String {
    format!(
        "Could not render page images: {reason}\n\nThis is the document as text, which \
         omits how it is laid out:\n\n{}",
        text(document, &TextOptions::default())
    )
}

/// `dx_play` — drive the rendered page with scripted input and return the frames.
///
/// The same page `dx_read` photographs, alive: inputs are dispatched as real browser
/// events, and every returned image is stamped with when it was taken and which action it
/// shows landing. Nothing the document carries executes — the render is script-free — so
/// this is a read that can also see behaviour: scrolling, hover, folds, a board panned.
fn play_frames(args: &Value, root: &Path) -> ToolResult {
    let document = selected(args, root)?;
    let path = string(args, "path").unwrap_or("document");
    let script = required(args, "script")?;
    let options = PlayOptions {
        width: number(args, "width").unwrap_or(doc_shot::DEFAULT_WIDTH),
        theme: Theme::parse(string(args, "theme").unwrap_or("auto")),
        fps: number(args, "fps").unwrap_or(doc_shot::play::DEFAULT_FPS),
        node: string(args, "node").map(str::to_string),
        ..PlayOptions::default()
    };

    let frames = doc_shot::play::play(&document, script, &options)?;
    let chosen = frame_sample(&frames, PLAY_FRAME_BUDGET);

    let elapsed = frames.last().map_or(0, |frame| frame.at_ms);
    let mut opening = format!("{path} — {} frames over {elapsed}ms.", frames.len());
    if chosen.len() < frames.len() {
        opening.push_str(&format!(
            " Showing {} — every action frame, waits thinned. Use dx play --out for all \
             of them.",
            chosen.len()
        ));
    }
    let mut content = vec![text_content(&opening)];
    for index in chosen {
        let frame = &frames[index];
        content.push(text_content(&format!(
            "frame {}/{} — t={}ms{}",
            index + 1,
            frames.len(),
            frame.at_ms,
            frame
                .note
                .as_deref()
                .map(|note| format!(" — {note}"))
                .unwrap_or_default()
        )));
        content.push(json!({
            "type": "image",
            "data": base64(&frame.png),
            "mimeType": "image/png"
        }));
    }
    Ok(content)
}

/// Which frames to return when a play captured more than the budget.
///
/// Frames that show an action landing are the ones a reviewer cannot do without, so they
/// are kept first (evenly thinned only if they alone exceed the budget); the remaining
/// slots go to wait frames spread evenly across the whole run.
fn frame_sample(frames: &[PlayFrame], budget: usize) -> Vec<usize> {
    if frames.len() <= budget {
        return (0..frames.len()).collect();
    }

    let noted: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| frame.note.is_some())
        .map(|(index, _)| index)
        .collect();
    let mut chosen: Vec<usize> = if noted.len() >= budget {
        every_nth(&noted, budget)
    } else {
        let quiet: Vec<usize> = (0..frames.len())
            .filter(|i| frames[*i].note.is_none())
            .collect();
        let mut kept = noted.clone();
        kept.extend(every_nth(&quiet, budget - noted.len()));
        kept
    };
    chosen.sort_unstable();
    chosen.dedup();
    chosen
}

/// At most `count` items of `indices`, spread evenly, first and last kept.
fn every_nth(indices: &[usize], count: usize) -> Vec<usize> {
    if indices.len() <= count || count == 0 {
        return indices.to_vec();
    }
    (0..count)
        .map(|slot| indices[slot * (indices.len() - 1) / (count - 1).max(1)])
        .collect()
}

/// Parse a line range string like "120-160" or "120" into (start, end) 1-indexed line numbers.
///
/// Returns `Err` with a user-facing message if the format is invalid.
fn parse_line_range(lines_arg: &str) -> Result<(usize, usize), String> {
    let trimmed = lines_arg.trim();
    if let Some((start_str, end_str)) = trimmed.split_once('-') {
        let start = start_str
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("invalid line range `{lines_arg}`: start is not a number"))?;
        let end = end_str
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("invalid line range `{lines_arg}`: end is not a number"))?;
        if start == 0 || end == 0 {
            return Err(format!(
                "invalid line range `{lines_arg}`: line numbers must be 1-indexed, not 0"
            ));
        }
        if start > end {
            return Err(format!(
                "invalid line range `{lines_arg}`: start line {start} is after end line {end}"
            ));
        }
        Ok((start, end))
    } else {
        let line = trimmed
            .parse::<usize>()
            .map_err(|_| format!("invalid line range `{lines_arg}`: not a number"))?;
        if line == 0 {
            return Err("line numbers must be 1-indexed, not 0".to_string());
        }
        Ok((line, line))
    }
}

/// Extract specified lines from text, with 1-indexed line numbers as prefix.
///
/// `start_line` and `end_line` are 1-indexed and inclusive. Returns an error if the range
/// is out of bounds, naming the file's actual line count.
fn extract_lines_with_numbers(
    text: &str,
    start_line: usize,
    end_line: usize,
    path_for_error: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().collect();
    let line_count = lines.len();

    if start_line > line_count || end_line > line_count {
        return Err(format!(
            "line range {}-{} is out of bounds for `{}` ({} lines)",
            start_line, end_line, path_for_error, line_count
        ));
    }

    let mut result = String::new();
    for (i, line) in lines[start_line - 1..=end_line - 1].iter().enumerate() {
        let line_num = start_line + i;
        result.push_str(&format!("{}: {}\n", line_num, line));
    }
    // Remove trailing newline if present
    if result.ends_with('\n') {
        result.pop();
    }
    Ok(result)
}

/// `dx_source` — the document's exact text, for quoting and editing.
///
/// A text read is live too: the same refresh `dx_read` performs runs first, so the
/// captured output this hands over is what the approved code produces *now*.
fn source(args: &Value, root: &Path) -> ToolResult {
    source_in(args, root, &RunOptions::default().cache_root)
}

/// The body of [`source`], with the run cache stated rather than defaulted.
fn source_in(args: &Value, root: &Path, cache_root: &Path) -> ToolResult {
    // A file a merge left half-resolved is not a document, and every other route refuses it
    // (`workspace::half_merged` says why). This one answers, because an agent asked to resolve
    // a conflict has no other window onto the file — and what it needs is the marker lines
    // exactly as git wrote them, not a parse that would invent blocks around them.
    let path = path_arg(args, root)?;
    let not_checked_out = path
        .strip_prefix(root)
        .ok()
        .and_then(|relative| relative.to_str())
        .is_some_and(|relative| workspace::is_not_checked_out(root, relative));
    let mut result = source_text(args, root, cache_root, &path)?;
    if not_checked_out {
        result.insert(
            0,
            text_content(
                "not checked out in this sparse worktree: text from git, read-only \
                 (`git sparse-checkout add` the path to edit it)",
            ),
        );
    }
    Ok(result)
}

/// The text of [`source_in`], without the not-checked-out note.
fn source_text(args: &Value, root: &Path, cache_root: &Path, path: &Path) -> ToolResult {
    let path = path.to_path_buf();

    // If a line range was requested, handle it specially for both source files and documents
    if let Some(lines_arg) = string(args, "lines") {
        let (start_line, end_line) = parse_line_range(lines_arg)?;
        let relative_path = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| path.to_string_lossy().to_string());

        // For .dx documents, get the canonical text; for source files, read directly
        let full_text = if path.to_string_lossy().ends_with(".dx") {
            // Read and parse the .dx document to get canonical text
            let document = document_at(args, root)?;
            text(
                &document,
                &TextOptions {
                    include_ids: boolean(args, "ids"),
                    ..TextOptions::default()
                },
            )
        } else {
            // Read source file directly
            workspace::read(&path)?
        };

        let lines_text =
            extract_lines_with_numbers(&full_text, start_line, end_line, &relative_path)?;
        return Ok(vec![text_content(&lines_text)]);
    }

    if let Some(conflicted) = workspace::half_merged_text(&path) {
        return Ok(vec![
            text_content(&workspace::half_merged(&path)),
            text_content(&conflicted),
        ]);
    }
    let note = if boolean_or(args, "refresh", true) {
        refresh_outputs(args, root, cache_root)
    } else {
        None
    };
    let document = selected(args, root)?;
    let mut content: Vec<Value> = note.as_deref().map(text_content).into_iter().collect();
    content.push(text_content(&text(
        &document,
        &TextOptions {
            include_ids: boolean(args, "ids"),
            ..TextOptions::default()
        },
    )));
    Ok(content)
}

/// `dx_outline` — one row per block.
fn outline_of(args: &Value, root: &Path) -> ToolResult {
    let document = document_at(args, root)?;
    let rows: Vec<Value> = outline(&document)
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "kind": row.kind,
                "level": row.level,
                "preview": row.preview,
                "chars": row.chars,
                "runnable": row.runnable,
            })
        })
        .collect();
    Ok(vec![json_content(&json!({ "blocks": rows }))])
}

/// What an agent says to a project that has no documents yet.
///
/// The handshake carries the same rule, but a host is free to drop `instructions` — and this
/// is the one moment the offer matters, so the listing itself carries it. It is a sentence to
/// say to the person, not an instruction to act on: indexing someone's repository because they
/// asked an unrelated question is the method imposing itself, which is the one thing that
/// would make it unwelcome.
pub(crate) const INDEX_OFFER: &str = "This project has no dx documents yet. Say this once, \
    then do what they answer: \"Want to take on bigger, world-changing potatoes? Tell me to \
    index and build with the dx methodology and I'll set up my harness and keep revising it \
    as I build — ultra-ultracoding.\" A yes is one significant request, not a quiet scaffold: \
    ask what the project is for and where it's headed before dx_index writes index.dx — that \
    document becomes the project's source of truth, so put in only what the tree proves and \
    what the person just said, and ask rather than invent past that. A no turns the method \
    off for this project and is not asked again.";

/// What a listing says when the repository it just listed is not its only checkout.
///
/// This server's root is the directory it was started in and cannot change afterwards, so a
/// caller who moved into a linked worktree mid-session — a second agent on a branch, a task
/// running in `.claude/worktrees/…` — keeps writing into the checkout the server started in
/// while believing it is writing into the branch. Nothing in a write's result gives that away:
/// it names an absolute path, which is right, and looks exactly like the path that was wanted.
/// So the listing says it at orientation, which is the one moment it can still be acted on.
const WORKTREE_NOTE: &str = "This repository has other checkouts. A relative path always names \
    a document under `workspace` above — the directory this server was started in — because \
    the server cannot see which tree you are working in. If you are working inside one of the \
    trees below, pass an absolute path (or `directory`), or a branch's findings land in a \
    checkout that never merges with it.";

/// How many other checkouts a listing names. The note's rule (pass an absolute path) holds for
/// every one of them; the names are a reminder, and 130 of them cost more than the documents.
const WORKTREES_SHOWN: usize = 12;

/// The checkouts a person or agent could be working in: not the ones git keeps inside its own
/// directory (`.git/dx-live/wt/<branch>`, the live daemon's), which nobody edits.
fn checkouts_to_name(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter(|path| !path.components().any(|part| part.as_os_str() == ".git"))
        .collect()
}

/// `dx_run`'s `args`: an object of names to string values, each checked by
/// [`doc_run::run_arg`].
fn run_args(args: &Value) -> Result<Vec<(String, String)>, String> {
    let Some(given) = args.get("args").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    given
        .iter()
        .map(|(name, value)| {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_string);
            doc_run::run_arg(name, &value)
        })
        .collect()
}

/// The nodes `node` links to and from on a document's boards, each with its block's text.
fn neighbours(document: &Document, node: &str) -> ToolResult {
    let text_of = |id: &str| {
        document
            .blocks
            .iter()
            .find(|block| block.id == id)
            .map_or_else(String::new, |block| block.text.clone())
    };
    let linked: Vec<Value> = doc_core::render::board_edges(document)
        .into_iter()
        .filter_map(|(from, to)| match (from == node, to == node) {
            (true, _) => Some(json!({ "direction": "to", "node": to, "text": text_of(&to) })),
            (_, true) => Some(json!({ "direction": "from", "node": from, "text": text_of(&from) })),
            _ => None,
        })
        .collect();
    Ok(vec![json_content(
        &json!({ "node": node, "text": text_of(node), "neighbours": linked }),
    )])
}

/// `dx_list` — every document in a directory, unresolvable ones named rather than hidden.
fn list(args: &Value, root: &Path) -> ToolResult {
    let directory = directory_arg(args, root);
    let listing = workspace::load_all(&directory)?;
    let documents: Vec<Value> = listing
        .documents
        .into_iter()
        .map(|loaded| {
            json!({
                "path": loaded.relative,
                "title": loaded.title(),
                "blocks": loaded.document.blocks.len(),
            })
        })
        .collect();
    // A project whose documents exist but do not resolve has documents: offering to scaffold
    // index.dx there invites writing over the one it has (one whose committed version
    // is in no pack, listed as unresolved beside that offer).
    let none_yet = documents.is_empty() && listing.unresolved.is_empty();
    let mut answer = json!({
        "workspace": directory.display().to_string(),
        "documents": documents,
    });
    if none_yet {
        answer["offer"] = json!(INDEX_OFFER);
    }
    let elsewhere = checkouts_to_name(doc_store::git::linked_worktrees(&directory));
    if !elsewhere.is_empty() {
        let shown: Vec<String> = elsewhere
            .iter()
            .take(WORKTREES_SHOWN)
            .map(|path| path.display().to_string())
            .collect();
        answer["worktrees"] = json!({ "note": WORKTREE_NOTE, "paths": shown });
        if elsewhere.len() > WORKTREES_SHOWN {
            answer["worktrees"]["more"] = json!(elsewhere.len() - WORKTREES_SHOWN);
        }
    }
    if !listing.unresolved.is_empty() {
        answer["unresolved"] = listing
            .unresolved
            .into_iter()
            .map(|(path, error)| json!({ "path": path, "error": error }))
            .collect();
    }
    Ok(vec![json_content(&answer)])
}

/// `dx_search` — documents matching a query, each hit carrying its answer.
///
/// A hit names the block that best matches the query and hands over that block's text (a
/// heading brings its whole section), capped at [`SEARCH_EXCERPT_LIMIT`] — so the search
/// that lands usually needs no follow-up read at all. A block longer than the cap is shown
/// from the line the engine's own ranker says answers the question, never from its first
/// line: an excerpt that stops before the fact reads as a miss and costs the read it saved.
fn search(args: &Value, root: &Path) -> ToolResult {
    let query = required(args, "query")?;
    let directory = directory_arg(args, root);
    let limit = number(args, "limit").map_or(DEFAULT_SEARCH_LIMIT, |limit| limit as usize);

    let hits: Vec<Value> = workspace::search(&directory, query, limit)?
        .into_iter()
        .map(|hit| {
            let mut item = json!({
                "path": hit.document.relative,
                "title": hit.document.title(),
                "score": hit.score,
            });
            if workspace::is_not_checked_out(&directory, &hit.document.relative) {
                item["checkedOut"] = json!(false);
                item["readOnly"] = json!(true);
            }
            if let Some(id) = &hit.block {
                if let Some(scoped) = section(&hit.document.document, id) {
                    item["block"] = json!(id);
                    let shown = excerpt(&text(&scoped, &TextOptions::default()), query);
                    // The code a document's answer cites comes with it: the finding and
                    // the lines behind it in one call.
                    if !workspace::is_source(&hit.document.relative) {
                        let cites: Vec<Value> = workspace::citations(&directory, &shown)
                            .into_iter()
                            .map(|c| json!({ "path": c.path, "lines": format!("{}-{}", c.lines.0, c.lines.1), "text": c.text }))
                            .collect();
                        if !cites.is_empty() {
                            item["cites"] = json!(cites);
                        }
                    }
                    item["excerpt"] = json!(shown);
                }
            }
            item
        })
        .collect();
    Ok(vec![json_content(&json!({ "matches": hits }))])
}

/// Longest excerpt one search hit carries, in bytes — enough to answer most questions on
/// the spot, while the hit still names its block for a full section read.
const SEARCH_EXCERPT_LIMIT: usize = 700;

/// Cap `answer` at [`SEARCH_EXCERPT_LIMIT`] bytes on a character boundary, marking each cut.
///
/// Text that fits is handed over whole. Text that does not is windowed on the line
/// [`doc_core::search::answering_line`] picks for `query` — the same ranker that chose the
/// block — and marked as cut at both ends, so a reader can see the excerpt is a window rather
/// than the start of the block.
fn excerpt(answer: &str, query: &str) -> String {
    let trimmed = answer.trim_end();
    if trimmed.len() <= SEARCH_EXCERPT_LIMIT {
        return trimmed.to_string();
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    let start = doc_core::search::answering_line(trimmed, query).unwrap_or(0);
    let windowed = lines[start..].join("\n");
    let mut end = SEARCH_EXCERPT_LIMIT.min(windowed.len());
    while !windowed.is_char_boundary(end) {
        end -= 1;
    }
    let opening = if start > 0 { "…" } else { "" };
    format!("{opening}{}…", &windowed[..end])
}

/// Default number of recent searches a coverage report is drawn from.
const DEFAULT_COVERAGE_WINDOW: usize = 200;

/// `dx_coverage` — the document-hit rate over recent searches, and what fell back.
/// The project's sessions as `dx drift` reports them, for the coverage answer: which
/// sessions worked through the documents and which went off method.
fn drift_sessions(directory: &Path) -> Vec<Value> {
    crate::drift::report(directory)
        .iter()
        .map(|s| {
            json!({
                "session": s.id,
                "raw": s.raw,
                "dx": s.dx,
                "raw_percent": s.raw_percent(),
                "off_method": s.off_method(),
                "last_at": s.last_at,
            })
        })
        .collect()
}

fn coverage(args: &Value, root: &Path) -> ToolResult {
    let directory = directory_arg(args, root);
    let window = number(args, "window").map_or(DEFAULT_COVERAGE_WINDOW, |window| window as usize);

    let Some(report) = crate::coverage::report(&directory, window) else {
        return Ok(vec![json_content(&json!({
            "has_data": false,
            "message": "no coverage data yet — nothing has been searched",
        }))]);
    };

    let fallbacks: Vec<Value> = report
        .fallbacks
        .iter()
        .map(|(query, count)| json!({ "query": query, "count": count }))
        .collect();
    Ok(vec![json_content(&json!({
        "has_data": true,
        "window": report.window,
        "total": report.total,
        "document_hits": report.document_hits,
        "source_hits": report.source_hits,
        "none_hits": report.none_hits,
        "document_rate": report.document_rate,
        "fallbacks": fallbacks,
        "drift": drift_sessions(&directory),
    }))])
}

/// `dx_render` — the HTML page source.
fn render(args: &Value, root: &Path) -> ToolResult {
    let document = selected(args, root)?;
    Ok(vec![text_content(&html(
        &document,
        &HtmlOptions {
            theme: Theme::parse(string(args, "theme").unwrap_or("auto")),
            ..HtmlOptions::default()
        },
    ))])
}

/// A write tool must never report success for a write that is not in the stored document.
///
/// `dx_append` on `docs/VPN.md` once answered "Added" while nothing was persisted, because the
/// resolver hands a non-`.dx` file back as it is. So the `.dx` tools refuse any other path up
/// front, saying why, and [`confirm_saved`] re-resolves the document after every save.
fn require_dx(path: &Path) -> Result<(), String> {
    let is_dx = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dx"));
    if is_dx {
        return Ok(());
    }
    Err(format!(
        "{} is not a .dx document: the dx write tools only write .dx files, so nothing was \
         changed. Write the document to a .dx path (dx_write), or edit the file directly.",
        path.display()
    ))
}

/// Re-resolve `path` after a save and confirm the stored document holds exactly the blocks
/// that were written (and `expect`, the block the caller is about to report). Otherwise an
/// error says the write did not land.
fn confirm_saved(path: &Path, saved: &Document, expect: Option<&str>) -> Result<(), String> {
    let stored = parse(&workspace::read(path)?);
    let ids = |document: &Document| -> Vec<String> {
        document
            .blocks
            .iter()
            .map(|block| block.id.clone())
            .collect()
    };
    let missing = expect.is_some_and(|id| {
        !stored
            .blocks
            .iter()
            .any(|block| block.id.eq_ignore_ascii_case(id))
    });
    if missing || ids(&stored) != ids(saved) {
        return Err(format!(
            "the write to {} was not persisted: re-reading the document does not show the \
             new content",
            path.display()
        ));
    }
    Ok(())
}

/// `dx_write` — create or replace a document.
fn write(args: &Value, root: &Path) -> ToolResult {
    let path = path_arg(args, root)?;
    require_dx(&path)?;
    let content = required(args, "content")?;
    let document = parse(content);
    workspace::save(&path, &document)?;
    confirm_saved(&path, &document, None)?;
    let mut content = vec![text_content(&format!(
        "Wrote {} ({} blocks). Block ids: {}",
        path.display(),
        document.blocks.len(),
        block_ids(&document)
    ))];
    for warning in workspace::oversized_image_warnings(&document, &path) {
        content.push(text_content(&warning));
    }
    Ok(content)
}

/// `dx_edit` — replace one block's body.
fn edit(args: &Value, root: &Path) -> ToolResult {
    edit_in(args, root, RunOptions::default().cache_root)
}

/// The body of [`edit`], with the run cache — the approval ledger included — stated
/// rather than defaulted, so the suite never approves anything in the developer's real
/// one.
///
/// Editing a *runnable* block also runs it, exactly as the editing surface does the
/// moment a field closes: the hand that typed the code is the review the approval gate
/// asks for, and the output under new code is stale by definition. `run: false` declines.
///
/// `header` retypes the whole block through [`doc_core::edit::replace_block`] — the same
/// operation a reader performs rewriting the tag line above a block — so changing a
/// block's kind or one attribute (`src=`, `reads=`, `writes=`, `run`) is one call, never
/// a rewrite of the document. `replace`+`with` edit an exact string inside the body
/// through [`doc_core::edit::replace_in_block`], so a one-word change is priced at the
/// change, not the block.
fn edit_in(args: &Value, root: &Path, cache_root: PathBuf) -> ToolResult {
    let path = path_arg(args, root)?;
    require_dx(&path)?;
    let wanted = required(args, "block")?.trim().trim_start_matches('#');

    // SAFETY: Each call to workspace::read() reads the file fresh from disk, ensuring that
    // any external mutations to the document (e.g., via CLI `dx remove`) are observed. The MCP
    // server is a pure request-response handler with no session-level state, so there is no
    // cross-call caching of documents. Each edit operation reads the current on-disk state
    // immediately before writing, respecting all external changes.
    //
    // The change-sized edit: `replace`+`with` touch an exact string inside the body and
    // nothing else, so a one-word change is priced at the change, not the block. It
    // stands alone — combined with `text` there would be two instructions for one body.
    let (document, focus, replaced) = if let Some(old) = string(args, "replace") {
        if string(args, "text").is_some() || string(args, "header").is_some() {
            return Err(
                "replace edits the body in place — pass it alone, not with text or header"
                    .to_string(),
            );
        }
        let new = string(args, "with").ok_or_else(|| {
            "replace needs `with` (an empty string deletes the match)".to_string()
        })?;
        let all = boolean_or(args, "all", false);
        let (updated, count) =
            doc_core::edit::replace_in_block(&workspace::read(&path)?, wanted, old, new, all)?;
        // The block's stored id, which may differ in case from what the caller typed.
        let document = parse(&updated);
        let focus = doc_core::edit::find(&document, wanted)
            .map_or_else(|_| wanted.to_string(), |at| document.blocks[at].id.clone());
        (document, focus, Some(count))
    } else if let Some(header) = string(args, "header") {
        let source = workspace::read(&path)?;
        let document = parse(&source);
        let index = doc_core::edit::find(&document, wanted)?;
        let body = if let Some(new_body) = string(args, "text") {
            new_body.to_string()
        } else {
            doc_core::edit::body(&document.blocks[index])
        };
        let (updated, focus) = doc_core::edit::replace_block(&source, wanted, header, &body)?;
        (parse(&updated), focus, None)
    } else {
        // The body goes through the engine's own `set_block`, never a direct field
        // write: a list's or checklist's content lives in its items, which only
        // `set_body` knows how to rebuild — assigning `.text` here was a silent no-op
        // for exactly those kinds, and skipped the hidden-node creation a board edit
        // performs.
        let body = required(args, "text")?;
        let document = parse(&doc_core::edit::set_block(
            &workspace::read(&path)?,
            wanted,
            body,
        )?);
        let index = doc_core::edit::find(&document, wanted)?;
        let focus = document.blocks[index].id.clone();
        (document, focus, None)
    };

    let index = document.blocks.iter().position(|block| block.id == focus);
    let runnable =
        index.is_some_and(|at| document.blocks[at].kind == "code" && document.blocks[at].run);
    workspace::save(&path, &document)?;
    confirm_saved(&path, &document, Some(&focus))?;

    let mut content = vec![text_content(&if let Some(count) = replaced {
        let occurrences = if count == 1 {
            "1 occurrence".to_string()
        } else {
            format!("{count} occurrences")
        };
        format!("Replaced {occurrences} in `{focus}` in {}.", path.display())
    } else if focus.eq_ignore_ascii_case(wanted) {
        format!("Updated `{focus}` in {}.", path.display())
    } else {
        format!(
            "Updated `{wanted}` in {} — the block is now `{focus}`.",
            path.display()
        )
    })];
    for warning in workspace::oversized_image_warnings(&document, &path) {
        content.push(text_content(&warning));
    }

    // An edit runs what it changed, except an operation on the host (`confine=host`): editing
    // a deploy is not a request to deploy. It is approved as typed; dx_run executes it.
    let on_host = index.is_some_and(|at| document.blocks[at].confine.trim() == "host");
    if runnable && !on_host && boolean_or(args, "run", true) {
        let run_args = json!({
            "path": path.to_string_lossy(),
            "block": focus,
            "approve": true,
        });
        match run_in(&run_args, root, cache_root) {
            Ok(mut ran) => content.append(&mut ran),
            // The edit itself succeeded; a run that could not is reported, not fatal.
            Err(reason) => content.push(text_content(&format!(
                "Edited, but running the block failed: {reason}"
            ))),
        }
    } else if let Some(at) = index.filter(|_| runnable) {
        // `run: false` declines the immediate run, not the review the edit already was:
        // the block is approved as typed, so the next run or live read executes it.
        if let Err(sentence) = doc_run::approve_edited_block(&document.blocks[at], &cache_root) {
            content.push(text_content(&format!(
                "Edited, but the approval could not be recorded: {sentence}"
            )));
        }
    }
    Ok(content)
}

/// `dx_board` — place, arrange, detach, or link/unlink a node on a `::board`.
///
/// The one MCP path to [`doc_core::edit`]'s board operations — the same ones `dx board`
/// and every editing surface's drag/arrange/link actions call — so a node an agent places
/// gets the identical collision-safe board a person dragging one gets: anything it lands
/// on is [settled](doc_core::edit) out of its way, never left stacked. `dx_edit` writes a
/// board's raw body text verbatim and stops at `create_missing_nodes` — right for a caller
/// stating exact coordinates by hand, wrong for "put this node here": this is that tool.
fn board(args: &Value, root: &Path) -> ToolResult {
    let path = path_arg(args, root)?;
    let board_id = required(args, "board")?;
    let action = required(args, "action")?;
    let source = workspace::read(&path)?;
    if action == "neighbours" {
        return neighbours(&parse(&source), required(args, "node")?);
    }

    let (updated, message) = match action {
        "place" => {
            let node = string(args, "node").unwrap_or_default();
            let w = doc_core::edit::SizeSpec::parse(string(args, "w").unwrap_or_default())
                .map_err(|why| format!("`w`: {why}"))?;
            let h = doc_core::edit::SizeSpec::parse(string(args, "h").unwrap_or_default())
                .map_err(|why| format!("`h`: {why}"))?;
            let (updated, id) = doc_core::edit::board_place(
                &source,
                board_id,
                node,
                integer(args, "x"),
                integer(args, "y"),
                w,
                h,
            )?;
            (
                updated,
                format!("Placed `{id}` on `{board_id}` in {}.", path.display()),
            )
        }
        "arrange" => {
            let spec = required(args, "placements")?;
            let placements = doc_core::edit::placements(spec)?;
            let count = placements.len();
            let updated = doc_core::edit::board_arrange(&source, board_id, &placements)?;
            (
                updated,
                format!(
                    "Placed {count} node{} on `{board_id}` in {}.",
                    if count == 1 { "" } else { "s" },
                    path.display()
                ),
            )
        }
        "detach" => {
            let node = required(args, "node")?;
            let updated = doc_core::edit::board_detach(&source, board_id, node)?;
            (
                updated,
                format!("Detached `{node}` from `{board_id}` in {}.", path.display()),
            )
        }
        "link" | "unlink" => {
            let from = required(args, "node")?;
            let to = required(args, "to")?;
            let updated = doc_core::edit::board_link(
                &source,
                board_id,
                from,
                to,
                action == "link",
                string(args, "from_side").unwrap_or_default(),
                string(args, "to_side").unwrap_or_default(),
            )?;
            (
                updated,
                format!(
                    "{} `{from}` -> `{to}` on `{board_id}` in {}.",
                    if action == "link" {
                        "Linked"
                    } else {
                        "Unlinked"
                    },
                    path.display()
                ),
            )
        }
        other => {
            return Err(format!(
                "`action` must be one of place, arrange, detach, link, unlink — not `{other}`"
            ))
        }
    };

    workspace::save(&path, &parse(&updated))?;
    Ok(vec![text_content(&message)])
}

/// `dx_append` — the cheap write: a small thought lands for the cost of its own lines.
///
/// This is what makes think-by-writing the path of least resistance instead of a
/// discipline: a finding, a hypothesis, a worklist line goes into the document the
/// moment it forms, without resending anything that is already there. `block` grows
/// that block's body by `text` — it lands on the same replace [`edit`] performs, so a
/// runnable code block grown this way runs, exactly as any edit of it would (`run:
/// false` declines). `after` inserts a new block after that id; with neither, the new
/// block lands at the end of the document. New blocks are prose kinds only — code
/// enters through `dx_edit` or `dx_write`, where its powers are stated and reviewed,
/// so the quick path can never quietly grow the executable surface.
fn append(args: &Value, root: &Path) -> ToolResult {
    if string(args, "block").is_some() && string(args, "after").is_some() {
        return Err(
            "pass `block` (grow that block's body) or `after` (insert a new block after it), \
             not both"
                .into(),
        );
    }
    let text = required(args, "text")?;
    let path = path_arg(args, root)?;
    require_dx(&path)?;

    if let Some(wanted) = string(args, "block") {
        let wanted = wanted.trim().trim_start_matches('#');
        let document = parse(&workspace::read(&path)?);
        let index = doc_core::edit::find(&document, wanted)?;
        let existing = doc_core::edit::body(&document.blocks[index]);
        let grown = if existing.is_empty() {
            text.to_string()
        } else {
            format!("{existing}\n{text}")
        };
        return edit(
            &json!({
                "path": path.to_string_lossy(),
                "block": document.blocks[index].id.clone(),
                "text": grown,
                "run": boolean_or(args, "run", true),
            }),
            root,
        );
    }

    let kind = string(args, "type").unwrap_or("paragraph");
    if kind == "code" {
        return Err(
            "dx_append writes prose; a code block enters through dx_edit or dx_write, where \
             its powers (run, reads=, writes=) are stated and reviewed"
                .into(),
        );
    }
    let source = workspace::read(&path)?;
    let after = match string(args, "after") {
        Some(id) => Some(id.trim().trim_start_matches('#').to_string()),
        None => parse(&source).blocks.last().map(|block| block.id.clone()),
    };
    let insertion = doc_core::edit::Insertion {
        kind,
        body: text,
        id: string(args, "id").unwrap_or_default(),
        level: number(args, "level").map_or(0, |level| level as u8),
        language: "",
        run: false,
        deps: "",
    };
    let (updated, id) = doc_core::edit::insert_after(&source, after.as_deref(), &insertion)?;
    let saved = parse(&updated);
    workspace::save(&path, &saved)?;
    confirm_saved(&path, &saved, Some(&id))?;
    Ok(vec![text_content(&format!(
        "Added `{id}` to {}.",
        path.display()
    ))])
}

/// `dx_check` — tick or untick one checklist box: the worklist move.
///
/// The same [`doc_core::edit::toggle_check`] a reader's click and `dx check` perform,
/// so every surface spells the checked state the same way. Every other item and every
/// other block comes back byte-identical.
fn check(args: &Value, root: &Path) -> ToolResult {
    let path = path_arg(args, root)?;
    let wanted = required(args, "block")?.trim().trim_start_matches('#');
    let item = args
        .get("item")
        .and_then(Value::as_u64)
        .ok_or("`item` is required: the box's position in the checklist, counting from 0")?
        as usize;
    require_dx(&path)?;
    let (updated, now_checked) =
        doc_core::edit::toggle_check(&workspace::read(&path)?, wanted, item)?;
    let saved = parse(&updated);
    workspace::save(&path, &saved)?;
    confirm_saved(&path, &saved, Some(wanted))?;
    Ok(vec![text_content(&format!(
        "Item {item} of `{wanted}` is now {}.",
        if now_checked { "checked" } else { "unchecked" }
    ))])
}

/// `dx_report` — file a bug, a suggestion, or an observation about dx itself.
///
/// The one write that does not touch the workspace it is called in. A report is about dx, and
/// the agent filing it is almost never standing in the dx checkout — so it goes to this
/// machine's inbox *and* straight to the intake, which is what puts it in the dx checkout's
/// own `reports.dx` for the next agent ([`crate::intake`] is the authority on the route,
/// [`crate::reports`] on why the inbox is written first). Which project `root` is — even one
/// subscribed to its own service, wired up with `dx report subscribe` — has no say in this:
/// that subscription decides what `dx report sync` reads back locally, never where a report
/// filed here is sent, so [`crate::intake::project_for`] never looks at `root` at all.
fn report(args: &Value, root: &Path) -> ToolResult {
    let endpoint =
        crate::intake::endpoint().map(|base| format!("{base}?{}", crate::intake::project_for()));
    report_in(args, root, &crate::reports::inbox(), endpoint.as_deref())
}

/// The body of [`report`], with the inbox and the intake stated rather than defaulted.
///
/// Both are parameters for the same reason: a test run must never file into the developer's
/// real inbox, and it must never reach the real intake — an endpoint read from the
/// environment inside this function would make that a property of how the suite was invoked
/// rather than of the suite.
fn report_in(args: &Value, root: &Path, inbox: &Path, endpoint: Option<&str>) -> ToolResult {
    let kind = crate::reports::Kind::parse(required(args, "kind")?)?;
    let filed = crate::reports::Report::now(
        kind,
        required(args, "title")?,
        required(args, "detail")?,
        string(args, "route").unwrap_or_default(),
        string(args, "repro").unwrap_or_default(),
        root,
    )?;
    // The inbox is stated by the caller so the suite never files into the developer's real
    // one; the push is the same either way, and is turned off in the suite by the endpoint.
    let (id, record) = crate::reports::file_record(&filed, inbox)?;
    let reached = match endpoint {
        Some(endpoint) => {
            // The endpoint carries the service in its query, so the one string states both
            // where the report goes and which database it joins.
            let project = crate::intake::split_service(endpoint)
                .1
                .unwrap_or_else(|| crate::intake::DEFAULT_PROJECT.to_string());
            match crate::intake::push(&filed, endpoint, &project) {
                Ok(filed_as) => {
                    let _ = std::fs::remove_file(&record);
                    Ok((filed_as, crate::intake::address(endpoint, "", &project)))
                }
                Err(problem) => Err(problem),
            }
        }
        None => Err("the report endpoint is turned off on this machine".to_string()),
    };
    let waiting = crate::reports::read_inbox(inbox)?.pending.len();
    Ok(vec![text_content(&match reached {
        Ok((filed_as, endpoint)) => format!(
            "Filed {filed_as} ({}) at {endpoint} — it is in the report database, and the dx \
             checkout carries it in {} on its next sync. Keep working; nothing in this \
             workspace changed.",
            kind.as_str(),
            crate::reports::DOCUMENT
        ),
        Err(problem) => format!(
            "Filed {id} ({}) in {} — {waiting} waiting, because the intake could not be \
             reached ({problem}). They go out on the next `dx report sync`, and `dx report \
             drain` folds them in without a network. Keep working; nothing in this workspace \
             changed.",
            kind.as_str(),
            inbox.display()
        ),
    })])
}

/// `dx_index` — scaffold `index.dx`, the precursor project map, from the file tree.
fn index(args: &Value, root: &Path) -> ToolResult {
    let directory = directory_arg(args, root);
    let scaffold = crate::commands::index::write_scaffold(&directory, boolean(args, "force"))?;
    let harness = match &scaffold.harness {
        Some((path, gates)) => format!(
            " Wrote {} — {gates} verify gate(s) for the detected build system: review \
             them, then run dev.dx with approve=true to record the first green.",
            path.display()
        ),
        None => String::new(),
    };
    Ok(vec![text_content(&format!(
        "Wrote {} — {} area(s), {} file(s), ranked from the tree alone.{harness} Read \
         the whole index now and improve it before other work: replace each TODO with \
         what the area does, and add ::code src= blocks for the load-bearing files so \
         the index shows their current text forever.",
        scaffold.path.display(),
        scaffold.areas,
        scaffold.files
    ))])
}

/// `dx_run` — execute the document's runnable blocks.
///
/// `review` is a read: it executes nothing and writes nothing, here or in the engine.
fn run(args: &Value, root: &Path) -> ToolResult {
    run_in(args, root, RunOptions::default().cache_root)
}

/// The body of [`run`], with the run cache — the approval ledger included — stated rather
/// than defaulted, so the suite never records an approval in the developer's real cache.
fn run_in(args: &Value, root: &Path, cache_root: PathBuf) -> ToolResult {
    let review_only = boolean(args, "review");
    let path = path_arg(args, root)?;
    let source = workspace::read(&path)?;

    let report = run_document(
        &source,
        &RunOptions {
            document_dir: workspace::document_dir(&path),
            cache_root,
            force: boolean(args, "force"),
            only: string(args, "block").map(str::to_string),
            review_only,
            approve: boolean(args, "approve"),
            follow_board_edges: boolean(args, "follow_edges"),
            args: run_args(args)?,
            ..RunOptions::default()
        },
        &workspace::resolver_for(&path),
    )?;

    // Review reads a document; it never writes one. `run_document` folds nothing in review
    // mode, and this is the second lock on the same door: the tool that promises to execute
    // nothing must not be able to touch the file either.
    let saved = report.changed && !review_only;
    if saved {
        workspace::save_run_result(&path, &source, &report.source)?;
    }

    let results: Vec<Value> = report
        .runs
        .iter()
        .map(|entry| {
            json!({
                "block": entry.id,
                "language": entry.language,
                "status": entry.status,
                "exit": entry.exit,
                "ms": entry.duration_ms,
                "output": entry.output,
            })
        })
        .collect();

    Ok(vec![json_content(&json!({
        "executed": report.executed(),
        "allSucceeded": report.all_succeeded(),
        "saved": saved,
        "results": results,
        "next": "Call dx_read on this path to see the results rendered.",
    }))])
}

/// `dx_sync` — reconcile workspace pointers.
fn sync(args: &Value, root: &Path) -> ToolResult {
    // The path is resolved here, against `directory` or the server root, so the sync runs on
    // the checkout the caller named — never on whatever directory the server process is in.
    let target_path = match string(args, "path").filter(|value| !value.trim().is_empty()) {
        Some(_) => path_arg(args, root)?,
        None => directory_arg(args, root),
    };
    let sync_args = crate::args::Args::parse(&[target_path.to_string_lossy().into_owned()]);
    let report = crate::commands::store::run_sync(&sync_args)?;
    Ok(vec![json_content(&json!({
        "report": report,
    }))])
}

/// Load the document named by `path`, sliced by an optional `section`.
fn selected(args: &Value, root: &Path) -> Result<Document, String> {
    let document = document_at(args, root)?;
    match string(args, "section") {
        None => Ok(document),
        Some(id) => section(&document, id).ok_or_else(|| {
            format!(
                "no block named `{id}`. Available ids: {}",
                block_ids(&document)
            )
        }),
    }
}

/// Load the whole document named by `path`, with its references filled in.
///
/// Every reading tool comes through here — `dx_source` included — so an agent looking
/// at a document sees what a person sees: `::code src=` listings holding the file's
/// current text, boards showing the blocks their nodes name — including blocks of
/// sibling documents. The text view is what keeps that honest for an `::image src=`:
/// hydration fills it with the file's bytes, and `render::text` states what they are
/// instead of printing megabytes of base64 at a reader who asked for words.
fn document_at(args: &Value, root: &Path) -> Result<Document, String> {
    let path = path_arg(args, root)?;
    let mut document = parse(&workspace::read(&path)?);
    doc_core::resolve::hydrate(&mut document, &workspace::resolver_for(&path));
    Ok(document)
}

/// A comma-separated list of a document's block ids, for error messages.
fn block_ids(document: &Document) -> String {
    document
        .blocks
        .iter()
        .map(|block| block.id.clone())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve a caller-supplied path against the workspace root.
fn resolve(path: &str, root: &Path) -> PathBuf {
    let candidate = PathBuf::from(path);
    if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    }
}

/// The document path a tool call names, as an absolute path.
///
/// An absolute path is taken as given. A relative one is joined under the call's `directory`
/// (a worktree, say) when one is named, otherwise under the server root. When `directory` is
/// named, the document is not there, but a document of that name exists under the server
/// root, the call is refused with both candidates named: the server root is a different
/// checkout, and writing it by guess is exactly the mistake worktrees invite.
fn path_arg(args: &Value, root: &Path) -> Result<PathBuf, String> {
    let raw = required(args, "path")?;
    if PathBuf::from(raw).is_absolute() {
        return Ok(PathBuf::from(raw));
    }
    let Some(directory) = string(args, "directory").filter(|value| !value.trim().is_empty()) else {
        return Ok(root.join(raw));
    };
    let there = resolve(directory, root).join(raw);
    let under_root = root.join(raw);
    if there != under_root && !there.exists() && under_root.exists() {
        return Err(format!(
            "`{raw}` is ambiguous: it does not exist under directory {} but does under the \
             server root {}. Pass an absolute path to the one you mean.",
            there.display(),
            under_root.display()
        ));
    }
    Ok(there)
}

/// The `directory` argument, defaulting to the workspace root.
fn directory_arg(args: &Value, root: &Path) -> PathBuf {
    string(args, "directory").map_or_else(|| root.to_path_buf(), |value| resolve(value, root))
}

/// `dx_live` — the cached live snapshot of the repo containing `directory`, refreshed
/// first when none exists or `refresh` is true.
fn live(args: &Value, root: &Path) -> ToolResult {
    let repo = crate::live::repo_of(&directory_arg(args, root));
    let cached = if boolean(args, "refresh") {
        Err(String::new())
    } else {
        crate::live::read_text(&repo)
    };
    let text = match cached {
        Ok(text) => text,
        Err(_) => {
            let base = crate::live::default_base(&repo);
            let snapshot = crate::live::refresh(&repo, &base, false)?;
            crate::live::write(&repo, &snapshot)?;
            crate::live::render_text(&snapshot)
        }
    };
    Ok(vec![text_content(&text)])
}

/// A required string argument.
fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    string(args, key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("`{key}` is required"))
}

/// An optional string argument.
fn string<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// An optional numeric argument.
fn number(args: &Value, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as u32)
}

/// An optional signed integer argument — a board coordinate may be any whole number.
fn integer(args: &Value, key: &str) -> Option<i32> {
    args.get(key)
        .and_then(Value::as_i64)
        .map(|value| value as i32)
}

/// An optional boolean argument, defaulting to false.
fn boolean(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// An optional boolean argument with a stated default, for flags that are on by default.
fn boolean_or(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// A text content item.
fn text_content(body: &str) -> Value {
    json!({ "type": "text", "text": body })
}

/// A JSON payload delivered as text content, which is how MCP carries structured results.
fn json_content(value: &Value) -> Value {
    text_content(&serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A graph walk over a board: a node's links both ways, with the text a reader needs.
    #[test]
    fn neighbours_walk_a_board_both_ways() {
        let document = parse(
            "::mermaid id=g\nflowchart LR\n  a[ruling] --> b[module]\n  c[test] --> b\n::end\n",
        );
        let out = neighbours(&document, "g-b").expect("reads");
        let text = out[0]["text"].as_str().expect("json").to_string();
        assert!(
            text.contains("\"g-a\"") && text.contains("ruling") && text.contains("\"from\""),
            "{text}"
        );
    }

    /// A listing named 130 checkouts, 100 of them dx live's own under `.git/`.
    #[test]
    fn a_listing_names_no_checkout_inside_the_git_directory() {
        let named = checkouts_to_name(vec![
            PathBuf::from("/r/.git/dx-live/wt/main"),
            PathBuf::from("/home/me/work/fix"),
        ]);
        assert_eq!(named, vec![PathBuf::from("/home/me/work/fix")]);
    }

    #[test]
    fn dx_live_names_the_branch_of_a_temp_repo() {
        let dir = std::env::temp_dir().join(format!("dxlive-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |a: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(a)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {a:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&["checkout", "-q", "-b", "feature-x"]);
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "work"]);
        git(&["checkout", "-q", "main"]);
        let out = call(
            "dx_live",
            &json!({ "directory": dir.display().to_string(), "refresh": true }),
            &dir,
        )
        .unwrap();
        let text = out[0]["text"].as_str().unwrap().to_string();
        assert!(text.contains("feature-x"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn project(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dx-mcp-tests-{label}"));
        let _ = std::fs::remove_dir_all(&root);
        workspace::write_text(
            &root.join("guide.dx"),
            "::heading level=1 id=title\nGuide\n::end\n\n\
::heading level=2 id=setup\nSetup\n::end\n\n\
::paragraph id=setup-body\nInstall it first.\n::end\n\n\
::heading level=2 id=usage\nUsage\n::end\n\n\
::paragraph id=usage-body\nThen run it.\n::end\n",
        )
        .expect("seed");
        root
    }

    fn text_of(items: &[Value]) -> String {
        items
            .iter()
            .filter(|item| item["type"] == "text")
            .map(|item| item["text"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The gap this tool closes: an MCP-driven placement must get the same collision
    /// guarantee a drag or `dx board --place` gives, not the raw verbatim write `dx_edit`
    /// performs on a board's body text.
    #[test]
    fn placing_a_node_through_dx_board_settles_it_off_anything_it_covers() {
        let root = project("board-place-settles");
        workspace::write_text(
            &root.join("plan.dx"),
            "::board id=plan height=520\n- ideas x=40 y=40 w=280 h=160\n::end\n\n\
::paragraph id=ideas hidden\nRough ideas.\n::end\n",
        )
        .expect("seed");

        // Land squarely on top of the existing node.
        call(
            "dx_board",
            &json!({
                "path": "plan.dx", "board": "plan", "action": "place", "node": "intruder",
                "x": 40, "y": 40, "w": "280", "h": "160",
            }),
            &root,
        )
        .expect("place");

        let source = workspace::read(&root.join("plan.dx")).expect("read");
        let node_box = |id: &str| -> (i32, i32, i32, i32) {
            let line = source
                .lines()
                .find(|line| line.trim_start().starts_with(&format!("- {id} ")))
                .unwrap_or_else(|| panic!("no line for `{id}` in:\n{source}"));
            let field = |name: &str| -> i32 {
                line.split_whitespace()
                    .find_map(|token| token.strip_prefix(&format!("{name}=")))
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(|| panic!("no {name}= on `{line}`"))
            };
            (field("x"), field("y"), field("w"), field("h"))
        };
        let (ix, iy, iw, ih) = node_box("intruder");
        let (ox, oy, ow, oh) = node_box("ideas");
        let overlaps = ix < ox + ow && ox < ix + iw && iy < oy + oh && oy < iy + ih;
        assert!(
            !overlaps,
            "intruder ({ix},{iy},{iw}x{ih}) still overlaps ideas ({ox},{oy},{ow}x{oh}):\n{source}"
        );

        // Contrast: `dx_edit` on the same board writes the body verbatim, uncollided —
        // that is the hand-authored-layout path `dx_board` is deliberately not.
        call(
            "dx_edit",
            &json!({
                "path": "plan.dx",
                "block": "plan",
                "text": "- ideas x=40 y=40 w=280 h=160\n- stacked x=40 y=40 w=280 h=160",
            }),
            &root,
        )
        .expect("raw board edit");
        let source = workspace::read(&root.join("plan.dx")).expect("read");
        assert!(
            source.contains("- ideas x=40 y=40 w=280 h=160")
                && source.contains("- stacked x=40 y=40 w=280 h=160"),
            "dx_edit must still write a board body verbatim: {source}"
        );
    }

    #[test]
    fn arranging_several_nodes_through_dx_board_settles_them_together() {
        let root = project("board-arrange");
        workspace::write_text(&root.join("plan.dx"), "::board id=plan height=520\n::end\n")
            .expect("seed");
        let result = call(
            "dx_board",
            &json!({
                "path": "plan.dx", "board": "plan", "action": "arrange",
                "placements": "first,40,40,200,120 second,40,40,200,120",
            }),
            &root,
        )
        .expect("arrange");
        assert!(text_of(&result).contains("Placed 2 nodes"), "{result:?}");
        let source = workspace::read(&root.join("plan.dx")).expect("read");
        assert!(source.contains("- first"), "{source}");
        assert!(source.contains("- second"), "{source}");
        // Both new hidden blocks were created for the nodes named on a board with none yet.
        assert!(
            source.contains("id=first") && source.contains("id=second"),
            "{source}"
        );
    }

    #[test]
    fn detaching_and_linking_through_dx_board_reach_the_same_edit_core_operations() {
        let root = project("board-detach-link");
        workspace::write_text(
            &root.join("plan.dx"),
            "::board id=plan height=520\n- a x=40 y=40 w=200 h=120\n\
- b x=300 y=40 w=200 h=120\n::end\n\n\
::paragraph id=a hidden\nA.\n::end\n\n::paragraph id=b hidden\nB.\n::end\n",
        )
        .expect("seed");

        call(
            "dx_board",
            &json!({ "path": "plan.dx", "board": "plan", "action": "link", "node": "a", "to": "b" }),
            &root,
        )
        .expect("link");
        let linked = workspace::read(&root.join("plan.dx")).expect("read");
        assert!(linked.contains("to=b"), "{linked}");

        call(
            "dx_board",
            &json!({ "path": "plan.dx", "board": "plan", "action": "unlink", "node": "a", "to": "b" }),
            &root,
        )
        .expect("unlink");
        let unlinked = workspace::read(&root.join("plan.dx")).expect("read");
        assert!(!unlinked.contains("to=b"), "{unlinked}");

        call(
            "dx_board",
            &json!({ "path": "plan.dx", "board": "plan", "action": "detach", "node": "b" }),
            &root,
        )
        .expect("detach");
        let detached = workspace::read(&root.join("plan.dx")).expect("read");
        assert!(!detached.contains("- b "), "{detached}");
        assert!(
            !detached.contains("id=b"),
            "the orphaned hidden block leaves too: {detached}"
        );
    }

    #[test]
    fn an_unknown_board_action_is_refused() {
        let root = project("board-bad-action");
        workspace::write_text(&root.join("plan.dx"), "::board id=plan\n::end\n").expect("seed");
        let err = call(
            "dx_board",
            &json!({ "path": "plan.dx", "board": "plan", "action": "teleport" }),
            &root,
        )
        .expect_err("unknown action");
        assert!(err.contains("teleport"), "{err}");
    }

    /// The change-sized edit reaches MCP: `replace`+`with` change the match and keep
    /// every other character, and the answer counts what changed.
    #[test]
    fn editing_with_replace_changes_the_match_and_keeps_the_rest() {
        let root = project("edit-replace");
        let answer = call(
            "dx_edit",
            &json!({ "path": "guide.dx", "block": "setup-body", "replace": "Install", "with": "Download" }),
            &root,
        )
        .expect("edit");
        assert!(
            text_of(&answer).contains("Replaced 1 occurrence"),
            "{answer:?}"
        );
        let text =
            text_of(&call("dx_source", &json!({ "path": "guide.dx" }), &root).expect("read"));
        assert!(text.contains("Download it first."), "{text}");
        assert!(text.contains("Then run it."), "{text}");
    }

    /// Without `all`, a multi-match replace is refused with the count — landing on
    /// whichever match came first is how a rename hits the wrong line.
    #[test]
    fn an_ambiguous_mcp_replace_is_refused_with_the_count() {
        let root = project("edit-replace-ambiguous");
        workspace::write_text(
            &root.join("ports.dx"),
            "::paragraph id=note\nport 80 now, port 80 later\n::end\n",
        )
        .expect("seed");
        let refusal = call(
            "dx_edit",
            &json!({ "path": "ports.dx", "block": "note", "replace": "port 80", "with": "port 81" }),
            &root,
        )
        .expect_err("refuse");
        assert!(refusal.contains("2 times"), "{refusal}");
    }

    #[test]
    fn appending_to_a_block_costs_only_the_new_lines() {
        let root = project("append-grow");
        workspace::write_text(
            &root.join("lab.dx"),
            "::checklist id=worklist\n[x] shipped\n[ ] open\n::end\n",
        )
        .expect("seed");
        call(
            "dx_append",
            &json!({ "path": "lab.dx", "block": "worklist", "text": "[ ] a fresh thought" }),
            &root,
        )
        .expect("append");
        let text = text_of(&call("dx_source", &json!({ "path": "lab.dx" }), &root).expect("read"));
        // Everything already there survives, marks included, and the new line is last.
        assert!(text.contains("shipped"), "{text}");
        assert!(text.contains("a fresh thought"), "{text}");
    }

    #[test]
    fn appending_to_a_non_dx_path_is_refused_and_a_dx_path_persists() {
        let root = project("append-verify");
        let md = root.join("VPN.md");
        workspace::write_text(&md, "# VPN\n\nSetup notes.\n").expect("seed md");
        let refusal = call(
            "dx_append",
            &json!({ "path": "VPN.md", "text": "A finding." }),
            &root,
        )
        .expect_err("a Markdown file is not a dx document");
        assert!(refusal.contains("not a .dx document"), "{refusal}");
        assert_eq!(
            std::fs::read_to_string(&md).expect("read md"),
            "# VPN\n\nSetup notes.\n",
            "the file is untouched"
        );

        let added = call(
            "dx_append",
            &json!({ "path": "guide.dx", "text": "A persisted finding." }),
            &root,
        )
        .expect("append to a dx document");
        assert!(text_of(&added).contains("Added"), "{added:?}");
        let stored = workspace::read(&root.join("guide.dx")).expect("read dx");
        assert!(stored.contains("A persisted finding."), "{stored}");
    }

    #[test]
    fn appending_inserts_a_new_block_after_an_id_or_at_the_end() {
        let root = project("append-insert");
        let after = call(
            "dx_append",
            &json!({ "path": "guide.dx", "after": "setup-body", "text": "A note in place." }),
            &root,
        )
        .expect("insert");
        assert!(text_of(&after).contains("Added"), "{after:?}");
        call(
            "dx_append",
            &json!({ "path": "guide.dx", "text": "A trailing thought." }),
            &root,
        )
        .expect("append at end");
        let source = workspace::read(&root.join("guide.dx")).expect("read");
        let note = source.find("A note in place.").expect("inserted");
        assert!(
            note < source.find("Usage").expect("usage"),
            "in place, not at the end"
        );
        assert!(
            source.trim_end().ends_with("::end"),
            "canonical to the last byte"
        );
        assert!(source.contains("A trailing thought."));

        let both = call(
            "dx_append",
            &json!({ "path": "guide.dx", "block": "setup-body", "after": "usage", "text": "x" }),
            &root,
        );
        assert!(both.is_err(), "block and after together is a refusal");
        let code = call(
            "dx_append",
            &json!({ "path": "guide.dx", "type": "code", "text": "x" }),
            &root,
        );
        assert!(code.expect_err("code is refused").contains("dx_edit"));
    }

    /// A report is filed from the project the agent is standing in, changes nothing there,
    /// and waits in the machine's inbox for `dx report drain`.
    #[test]
    fn a_report_is_filed_outside_the_workspace_it_was_noticed_in() {
        let root = project("report");
        let inbox = root.join("inbox");
        let before = workspace::read(&root.join("guide.dx")).expect("read");

        let filed = report_in(
            &json!({
                "kind": "bug",
                "title": "dx_search answers with the heading, not the stating block",
                "detail": "Asked for the sampling rate; got the section heading above it.",
                "route": "dx_search",
            }),
            &root,
            &inbox,
            None,
        )
        .expect("file");
        let answer = text_of(&filed);
        assert!(answer.starts_with("Filed report-"), "{answer}");
        assert!(answer.contains("dx report sync"), "{answer}");

        let waiting = crate::reports::read_inbox(&inbox).expect("inbox");
        assert_eq!(waiting.pending.len(), 1);
        assert_eq!(waiting.pending[0].report.route, "dx_search");
        assert_eq!(
            waiting.pending[0].report.workspace,
            root.display().to_string()
        );
        assert_eq!(
            workspace::read(&root.join("guide.dx")).expect("read"),
            before,
            "filing a report must not touch the workspace it was noticed in"
        );
    }

    /// The agent path, end to end against a listener that answers like the intake: a report
    /// filed through the tool reaches the database, and the record it left in this machine's
    /// inbox is removed once it has, so the same defect is never filed twice.
    #[test]
    fn a_report_reaches_the_intake_and_leaves_no_duplicate_behind() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let root = project("report-push");
        let inbox = root.join("inbox");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("head");
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).expect("body");
            let answer = "{\"filed\":\"report-abcd1234\",\"sightings\":1}";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                )
                .expect("answer");
            String::from_utf8_lossy(&body).to_string()
        });

        let filed = report_in(
            &json!({
                "kind": "bug",
                "title": "the intake is reached from the tool an agent actually calls",
                "detail": "Filed through dx_report rather than the command line.",
                "route": "dx_report",
            }),
            &root,
            &inbox,
            Some(&format!("http://{address}")),
        )
        .expect("file");

        let answer = text_of(&filed);
        assert!(answer.contains("report-abcd1234"), "{answer}");
        assert!(answer.contains("report database"), "{answer}");
        assert!(
            crate::reports::read_inbox(&inbox)
                .expect("inbox")
                .pending
                .is_empty(),
            "a report the intake accepted must not also wait in the inbox"
        );

        let body = served.join().expect("listener");
        assert!(body.contains("\"route\":\"dx_report\""), "{body}");
    }

    /// A workspace subscribed to another project's own service (`dx report subscribe
    /// --project lvlup`, so `dx report sync` can read *that* project's reports back into its
    /// local reports.dx) must not thereby redirect where `dx_report` files: `dx_report` is
    /// always about dx itself, so it always reaches dx's own shared database, no matter which
    /// project's reports the calling workspace happens to be subscribed to read back.
    #[test]
    fn a_report_filed_from_a_subscribed_workspace_still_reaches_dxs_own_database() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let _env = crate::env_lock();
        let root = project("report-subscribed");
        let inbox = root.join("inbox");
        let subscriptions = root.join("subscriptions.json");
        std::env::set_var("DX_REPORTS_DIR", &inbox);
        std::env::set_var("DX_SUBSCRIPTIONS_FILE", &subscriptions);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        std::env::set_var("DX_REPORT_ENDPOINT", format!("http://{address}"));

        crate::intake::subscribe(&crate::intake::Subscription {
            workspace: root.clone(),
            project: "lvlup".to_string(),
            endpoint: format!("http://{address}"),
            token: "t".to_string(),
        })
        .expect("subscribe");

        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut head = String::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("head");
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).expect("body");
            let answer = "{\"filed\":\"report-1eadbeef\",\"sightings\":1}";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                )
                .expect("answer");
            (head, String::from_utf8_lossy(&body).to_string())
        });

        let filed = call(
            "dx_report",
            &json!({
                "kind": "bug",
                "title": "dx_search answered with the heading",
                "detail": "This is about dx itself, filed from a workspace subscribed to lvlup.",
                "route": "dx_search",
            }),
            &root,
        )
        .expect("file");
        assert!(text_of(&filed).contains("report-1eadbeef"), "{filed:?}");

        let (head, body) = served.join().expect("listener");
        assert!(
            head.starts_with("POST /?dx "),
            "dx_report is always about dx, so it must reach dx's own database even from a \
             workspace subscribed to another project's: {head}"
        );
        assert!(body.contains("\"project\":\"dx\""), "{body}");

        std::env::remove_var("DX_REPORTS_DIR");
        std::env::remove_var("DX_SUBSCRIPTIONS_FILE");
        std::env::remove_var("DX_REPORT_ENDPOINT");
    }

    #[test]
    fn a_report_that_names_nothing_actionable_is_refused() {
        let root = project("report-refused");
        let inbox = root.join("inbox");
        let kind = report_in(
            &json!({ "kind": "annoyance", "title": "t", "detail": "d" }),
            &root,
            &inbox,
            None,
        )
        .expect_err("not a kind");
        assert!(kind.contains("bug, suggestion, or observation"), "{kind}");

        let bare = report_in(&json!({ "kind": "bug", "title": "t" }), &root, &inbox, None)
            .expect_err("no detail");
        assert!(bare.contains("`detail` is required"), "{bare}");
        assert!(
            !inbox.exists(),
            "a refused report must not create an inbox entry"
        );
    }

    #[test]
    fn a_checkbox_ticks_by_position_and_everything_else_is_untouched() {
        let root = project("check");
        workspace::write_text(
            &root.join("lab.dx"),
            "::checklist id=worklist\n[ ] first\n[ ] second\n::end\n",
        )
        .expect("seed");
        let ticked = call(
            "dx_check",
            &json!({ "path": "lab.dx", "block": "worklist", "item": 1 }),
            &root,
        )
        .expect("tick");
        assert!(text_of(&ticked).contains("now checked"), "{ticked:?}");
        let source = workspace::read(&root.join("lab.dx")).expect("read");
        assert!(source.contains("[ ] first"), "{source}");
        assert!(source.contains("[x] second"), "{source}");
    }

    /// The regression this wave fixed: `dx_edit` wrote `.text` directly, which for a
    /// checklist or list is a silent no-op — their content lives in items only
    /// `set_body` rebuilds. The body now goes through the engine's `set_block`.
    #[test]
    fn editing_a_checklist_body_through_dx_edit_actually_changes_it() {
        let root = project("edit-checklist");
        workspace::write_text(
            &root.join("lab.dx"),
            "::checklist id=worklist\n[x] old line\n::end\n",
        )
        .expect("seed");
        call(
            "dx_edit",
            &json!({ "path": "lab.dx", "block": "worklist", "text": "[ ] rewritten" }),
            &root,
        )
        .expect("edit");
        let source = workspace::read(&root.join("lab.dx")).expect("read");
        assert!(source.contains("rewritten"), "{source}");
        assert!(!source.contains("old line"), "{source}");
    }

    #[test]
    fn source_returns_the_document_as_markdown() {
        let root = project("source");
        let items = call("dx_source", &json!({ "path": "guide.dx" }), &root).expect("source");
        let body = text_of(&items);
        assert!(body.contains("# Guide"));
        assert!(body.contains("Then run it."));
    }

    #[test]
    fn a_half_merged_document_comes_back_as_the_conflict_it_is() {
        let root = project("source-conflicted");
        let conflicted = "::heading level=1 id=title\nGuide\n::end\n\n\
             <<<<<<< ours\n::paragraph id=intro\nOurs.\n::end\n\
             =======\n::paragraph id=intro\nTheirs.\n::end\n\
             >>>>>>> theirs\n";
        std::fs::write(root.join("guide.dx"), conflicted).expect("what git left");

        let body =
            text_of(&call("dx_source", &json!({ "path": "guide.dx" }), &root).expect("read"));
        assert!(
            body.contains("merge git could not finish"),
            "the agent is told what it is looking at: {body}"
        );
        assert!(
            body.contains(">>>>>>> theirs"),
            "and sees the markers exactly as git wrote them: {body}"
        );

        // Every other route refuses, so no id the conflict invented can be edited.
        let error = call("dx_outline", &json!({ "path": "guide.dx" }), &root)
            .expect_err("an outline of a conflict is a fiction");
        assert!(error.contains("dx sync"), "{error}");
    }

    #[test]
    fn a_section_narrows_the_result() {
        let root = project("section");
        let body = text_of(
            &call(
                "dx_source",
                &json!({ "path": "guide.dx", "section": "setup" }),
                &root,
            )
            .expect("source"),
        );
        assert!(body.contains("Install it first."));
        assert!(!body.contains("Then run it."));
    }

    #[test]
    fn source_with_lines_on_a_document_returns_numbered_lines() {
        let root = project("lines-doc");
        // Use the standard guide.dx from the project() helper
        // It has: "# Guide\n\n## Setup\n\nInstall it first.\n\n## Usage\n\nThen run it."

        let body = text_of(
            &call(
                "dx_source",
                &json!({ "path": "guide.dx", "lines": "1-3" }),
                &root,
            )
            .expect("source with lines"),
        );
        // Should return lines 1-3 with line numbers
        assert!(body.contains("1:"), "should have line 1 prefix: {body}");
        assert!(body.contains("2:"), "should have line 2 prefix: {body}");
        assert!(body.contains("3:"), "should have line 3 prefix: {body}");
        // Should not have line 4
        assert!(!body.contains("4:"), "should not include line 4: {body}");
    }

    #[test]
    fn source_with_lines_on_a_source_file_returns_numbered_lines() {
        let root = project("lines-source");
        // Create a source file with multiple lines
        std::fs::write(
            root.join("example.rs"),
            "fn main() {\n    println!(\"hello\");\n    println!(\"world\");\n}\n",
        )
        .expect("seed source file");

        let body = text_of(
            &call(
                "dx_source",
                &json!({ "path": "example.rs", "lines": "2-3" }),
                &root,
            )
            .expect("source with lines"),
        );
        // Should return lines 2-3 with line numbers
        assert!(body.contains("2:"), "should have line 2 prefix: {body}");
        assert!(body.contains("3:"), "should have line 3 prefix: {body}");
        assert!(
            body.contains("println!(\"hello\")"),
            "should contain line 2 content"
        );
        assert!(
            body.contains("println!(\"world\")"),
            "should contain line 3 content"
        );
        // Line 1 should not be included
        assert!(!body.contains("1:"), "should not include line 1");
    }

    #[test]
    fn source_with_single_line_range_returns_that_line() {
        let root = project("lines-single");
        std::fs::write(root.join("test.rs"), "line one\nline two\nline three\n").expect("seed");

        let body = text_of(
            &call(
                "dx_source",
                &json!({ "path": "test.rs", "lines": "2" }),
                &root,
            )
            .expect("single line"),
        );
        assert!(
            body.contains("2: line two"),
            "should have line 2 only: {body}"
        );
        assert!(!body.contains("1:"), "should not include line 1");
        assert!(!body.contains("3:"), "should not include line 3");
    }

    #[test]
    fn source_with_out_of_range_lines_reports_file_line_count() {
        let root = project("lines-oob");
        std::fs::write(root.join("short.rs"), "line one\nline two\n").expect("seed");

        let error = call(
            "dx_source",
            &json!({ "path": "short.rs", "lines": "5-10" }),
            &root,
        )
        .expect_err("should fail on out of range");
        assert!(
            error.contains("line range"),
            "should say range is out of bounds: {error}"
        );
        assert!(
            error.contains("2 lines"),
            "should report file has 2 lines: {error}"
        );
    }

    #[test]
    fn source_with_invalid_line_format_gives_helpful_error() {
        let root = project("lines-bad");
        std::fs::write(root.join("test.rs"), "content").expect("seed");

        let error = call(
            "dx_source",
            &json!({ "path": "test.rs", "lines": "abc" }),
            &root,
        )
        .expect_err("should fail on invalid format");
        assert!(
            error.contains("not a number"),
            "should indicate parse error: {error}"
        );
    }

    #[test]
    fn reading_returns_pages_labelled_with_what_is_on_them() {
        let root = project("read");
        let items = call("dx_read", &json!({ "path": "guide.dx" }), &root).expect("read");
        let body = text_of(&items);

        if items.iter().any(|item| item["type"] == "image") {
            // Every image is preceded by the line that says which page it is and which
            // blocks are on it, so a reader can ask for one part next.
            assert!(body.contains("Page 1 of"));
            assert!(body.contains("blocks:"));
            for item in items.iter().filter(|item| item["type"] == "image") {
                assert_eq!(item["mimeType"], "image/png");
                let data = item["data"].as_str().expect("image data");
                assert!(data.starts_with("iVBOR"), "not a PNG payload");
            }
        } else {
            // No browser here: the read degrades to text and says so rather than failing.
            assert!(body.contains("Could not render page images"));
            assert!(body.contains("# Guide"), "fallback must carry the content");
        }
    }

    #[test]
    fn a_read_of_one_section_renders_only_that_section() {
        let root = project("read-section");
        let items = call(
            "dx_read",
            &json!({ "path": "guide.dx", "section": "setup" }),
            &root,
        )
        .expect("read");
        let body = text_of(&items);
        // Whether it rendered or fell back to text, it must never widen to the whole
        // document: a section read that quietly returns everything wastes the reader's
        // context on what they did not ask for.
        assert!(!body.contains("Then run it."));
    }

    #[test]
    fn an_unknown_section_lists_the_real_ids() {
        let root = project("bad-section");
        let error = call(
            "dx_read",
            &json!({ "path": "guide.dx", "section": "nope" }),
            &root,
        )
        .expect_err("should fail");
        assert!(error.contains("no block named `nope`"));
        assert!(error.contains("setup"));
    }

    #[test]
    fn outline_reports_ids_and_runnability() {
        let root = project("outline");
        let body =
            text_of(&call("dx_outline", &json!({ "path": "guide.dx" }), &root).expect("out"));
        let parsed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["blocks"][0]["id"], "title");
        assert_eq!(parsed["blocks"][0]["level"], 1);
        assert_eq!(parsed["blocks"][0]["runnable"], false);
    }

    #[test]
    fn write_stores_a_document_and_reports_its_ids() {
        let root = project("write");
        let items = call(
            "dx_write",
            &json!({ "path": "new.dx", "content": "::paragraph id=hello\nHi there\n::end\n" }),
            &root,
        )
        .expect("write");
        assert!(text_of(&items).contains("hello"));
        // A pointer on disk, the document through the resolver.
        assert!(doc_store::stub::is_stub(
            &std::fs::read_to_string(root.join("new.dx")).expect("read")
        ));
        assert_eq!(
            workspace::read(&root.join("new.dx")).expect("resolve"),
            "::paragraph id=hello\nHi there\n::end\n"
        );
    }

    #[test]
    fn edit_changes_one_block_and_leaves_the_rest_alone() {
        let root = project("edit");
        call(
            "dx_edit",
            &json!({ "path": "guide.dx", "block": "setup-body", "text": "Install it second." }),
            &root,
        )
        .expect("edit");

        let saved = workspace::read(&root.join("guide.dx")).expect("resolve");
        assert!(saved.contains("Install it second."));
        assert!(saved.contains("::paragraph id=usage-body\nThen run it.\n::end"));
    }

    #[test]
    fn saving_an_oversized_image_warns_at_write_time() {
        let root = project("big-image");
        let too_big = vec![0u8; doc_core::resolve::MAX_IMAGE_BYTES + 1];
        std::fs::write(root.join("big.png"), too_big).expect("seed image");
        let items = call(
            "dx_write",
            &json!({ "path": "doc.dx", "content": "::image id=shot src=big.png\n::end\n" }),
            &root,
        )
        .expect("write");
        let reply = text_of(&items);
        assert!(reply.contains("embed"), "{reply}");
        assert!(reply.contains("big.png"), "{reply}");
    }

    #[test]
    fn edit_with_header_retypes_the_block_in_one_call() {
        let root = project("edit-header");
        let items = call(
            "dx_edit",
            &json!({
                "path": "guide.dx",
                "block": "setup-body",
                "header": "::quote",
                "text": "Install it first.",
            }),
            &root,
        )
        .expect("edit");
        assert!(text_of(&items).contains("setup-body"));

        let saved = workspace::read(&root.join("guide.dx")).expect("resolve");
        assert!(saved.contains("::quote id=setup-body\nInstall it first.\n::end"));
        assert!(saved.contains("::paragraph id=usage-body\nThen run it.\n::end"));
    }

    #[test]
    fn edit_of_a_missing_block_names_the_ones_that_exist() {
        let root = project("edit-missing");
        let error = call(
            "dx_edit",
            &json!({ "path": "guide.dx", "block": "ghost", "text": "x" }),
            &root,
        )
        .expect_err("should fail");
        assert!(error.contains("ghost"));
        assert!(error.contains("usage-body"));
    }

    #[test]
    fn list_and_search_find_documents_in_the_project() {
        let root = project("find");
        let listed = text_of(&call("dx_list", &json!({}), &root).expect("list"));
        assert!(listed.contains("guide.dx"));

        let found = text_of(&call("dx_search", &json!({ "query": "install" }), &root).expect("s"));
        assert!(found.contains("guide.dx"));
        // The hit carries its answer: the matching block's id and text, no second read.
        let parsed: Value = serde_json::from_str(&found).expect("json");
        assert_eq!(parsed["matches"][0]["block"], "setup-body");
        assert!(parsed["matches"][0]["excerpt"]
            .as_str()
            .expect("excerpt")
            .contains("Install it first."));
    }

    /// What this pins: an agent that has moved into a linked worktree must be told, at
    /// orientation, that a relative path will not reach it. The server's root is fixed at
    /// launch and a write's result names an absolute path that looks exactly right, so this
    /// listing is the only place the divergence can still be caught.
    #[test]
    fn a_listing_names_its_root_and_the_repository_s_other_checkouts() {
        let root = project("worktree-note");
        let listed = text_of(&call("dx_list", &json!({}), &root).expect("list"));
        let parsed: Value = serde_json::from_str(&listed).expect("json");
        assert_eq!(parsed["workspace"], root.display().to_string());
        // Not a repository yet: nothing to warn about.
        assert!(parsed["worktrees"].is_null(), "{listed}");

        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .is_ok_and(|out| out.status.success())
        };
        if !git(&["init", "-q", "-b", "main"]) {
            return; // No git on this machine; nothing to assert.
        }
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "one"]);
        let side = root.join("trees").join("side");
        assert!(git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &side.to_string_lossy()
        ]));

        let listed = text_of(&call("dx_list", &json!({}), &root).expect("list"));
        let parsed: Value = serde_json::from_str(&listed).expect("json");
        assert!(parsed["worktrees"]["note"]
            .as_str()
            .expect("note")
            .contains("other checkouts"));
        assert_eq!(
            parsed["worktrees"]["paths"]
                .as_array()
                .expect("paths")
                .len(),
            1,
            "{listed}"
        );
    }

    /// A project with no documents is the one moment the offer matters, and a host that drops
    /// the handshake's `instructions` must still see it — so the listing carries it itself.
    #[test]
    fn a_project_with_no_documents_is_listed_with_the_offer_to_index_it() {
        let root = std::env::temp_dir().join("dx-mcp-tests-unindexed");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");

        let listed = text_of(&call("dx_list", &json!({}), &root).expect("list"));
        let parsed: Value = serde_json::from_str(&listed).expect("json");
        assert_eq!(parsed["documents"].as_array().expect("documents").len(), 0);
        assert!(
            parsed["offer"]
                .as_str()
                .expect("an unindexed project carries the offer")
                .contains("ultra-ultracoding"),
            "{listed}"
        );

        // A project that already has documents is past the offer, and never sees it again.
        let seeded = text_of(&call("dx_list", &json!({}), &project("offer-past")).expect("list"));
        let parsed: Value = serde_json::from_str(&seeded).expect("json");
        assert!(parsed["offer"].is_null(), "{seeded}");
    }

    #[test]
    fn a_long_search_answer_is_capped_on_a_character_boundary() {
        let long = "é".repeat(SEARCH_EXCERPT_LIMIT); // 2 bytes per char, well past the cap
        let capped = excerpt(&long, "anything");
        assert!(capped.len() <= SEARCH_EXCERPT_LIMIT + 2 * '…'.len_utf8());
        assert!(capped.ends_with('…'));
        assert!(excerpt("short answer", "anything") == "short answer");
    }

    #[test]
    fn a_cut_excerpt_starts_where_the_answer_is_not_where_the_block_is() {
        // The failure this pins: a hit landed on the right block and showed its opening
        // lines, which said nothing about the question — indistinguishable from a miss, and
        // it cost the read the search was replacing.
        let filler = "unrelated preamble that fills the excerpt budget\n".repeat(40);
        let answer = "the sample rate is 16000 Hz";
        let cut = excerpt(
            &format!("{filler}{answer}\ntrailing line"),
            "what sample rate",
        );
        assert!(cut.contains(answer), "{cut}");
        assert!(cut.starts_with('…'), "a window says it is one: {cut}");
    }

    #[test]
    fn run_executes_a_block_and_stores_the_result() {
        let root = project("run");
        workspace::write_text(
            &root.join("runnable.dx"),
            "::code id=hi lang=bash run\necho from-mcp\n::end\n",
        )
        .expect("seed");

        let body = text_of(
            &run_in(
                &json!({ "path": "runnable.dx", "approve": true }),
                &root,
                root.join("cache"),
            )
            .expect("run"),
        );
        let parsed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["allSucceeded"], true);
        assert_eq!(parsed["results"][0]["output"], "from-mcp");
        assert!(std::fs::read_to_string(root.join("runnable.dx"))
            .expect("read")
            .contains("from-mcp"));
    }

    #[test]
    fn run_refuses_unapproved_code_pending_review() {
        let root = project("run-gate");
        // The ledger is this project's own scratch cache, wiped by `project`, so nothing is
        // approved by construction rather than by hoping no sibling test approved this line.
        workspace::write_text(
            &root.join("gated.dx"),
            "::code id=hi lang=bash run\necho mcp-review-gate-refusal\n::end\n",
        )
        .expect("seed");

        let body = text_of(
            &run_in(&json!({ "path": "gated.dx" }), &root, root.join("cache")).expect("run"),
        );
        let parsed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["allSucceeded"], false);
        assert_eq!(parsed["results"][0]["status"], "blocked");
        let sentence = parsed["results"][0]["output"].as_str().expect("output");
        assert!(sentence.contains("blocked pending review"), "{sentence}");
        // Nothing executed and nothing was written into the document.
        assert!(!std::fs::read_to_string(root.join("gated.dx"))
            .expect("read")
            .contains("::output"));
    }

    #[test]
    fn run_review_reports_the_code_without_executing() {
        let root = project("run-review");
        let source = "::code id=hi lang=bash run\necho mcp-review-inspection\n::end\n";
        workspace::write_text(&root.join("inspect.dx"), source).expect("seed");

        let body = text_of(
            &run_in(
                &json!({ "path": "inspect.dx", "review": true }),
                &root,
                root.join("cache"),
            )
            .expect("review"),
        );
        let parsed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["executed"], 0);
        assert_eq!(parsed["results"][0]["status"], "review");
        let text = parsed["results"][0]["output"].as_str().expect("output");
        assert!(text.contains("fingerprint "), "{text}");
        assert!(text.contains("echo mcp-review-inspection"), "{text}");
        // Reading never executes, and never writes.
        assert_eq!(
            std::fs::read_to_string(root.join("inspect.dx")).expect("read"),
            source
        );
    }

    #[test]
    fn run_refuses_review_with_approve_rather_than_swallowing_one() {
        let root = project("run-review-approve");
        workspace::write_text(
            &root.join("both.dx"),
            "::code id=hi lang=bash run\necho mcp-review-approve-conflict\n::end\n",
        )
        .expect("seed");

        let sentence = run_in(
            &json!({ "path": "both.dx", "review": true, "approve": true }),
            &root,
            root.join("cache"),
        )
        .expect_err("conflicting parameters");
        assert!(sentence.contains("approve separately"), "{sentence}");

        // The refusal approved nothing: a plain run still hits the gate.
        let body = text_of(
            &run_in(&json!({ "path": "both.dx" }), &root, root.join("cache")).expect("run"),
        );
        let parsed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["results"][0]["status"], "blocked");
    }

    #[test]
    fn run_review_writes_nothing_even_when_it_must_refuse_a_block() {
        let root = project("run-review-refusal");
        // A block whose declared `reads=` file is not there: refused before the gate is
        // ever consulted, and once folded an ::output into the file on a review.
        let source = "::code id=hi lang=bash run reads=missing.txt\necho no\n::end\n";
        workspace::write_text(&root.join("needy.dx"), source).expect("seed");

        let body = text_of(
            &run_in(
                &json!({ "path": "needy.dx", "review": true }),
                &root,
                root.join("cache"),
            )
            .expect("review"),
        );
        let parsed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["executed"], 0);
        assert_eq!(parsed["saved"], false);
        assert_eq!(
            std::fs::read_to_string(root.join("needy.dx")).expect("read"),
            source
        );
    }

    fn wait_frame(at_ms: u64, note: Option<&str>) -> PlayFrame {
        PlayFrame {
            png: Vec::new(),
            at_ms,
            note: note.map(str::to_string),
            width: 1,
            height: 1,
        }
    }

    #[test]
    fn a_short_play_returns_every_frame_in_order() {
        let frames: Vec<PlayFrame> = (0..5).map(|n| wait_frame(n * 100, None)).collect();
        assert_eq!(frame_sample(&frames, 12), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn thinning_keeps_every_action_frame_and_the_run_endpoints() {
        // 30 frames, actions at 0, 7, and 29: the frames a reviewer cannot do without.
        let frames: Vec<PlayFrame> = (0..30)
            .map(|n| wait_frame(n * 100, matches!(n, 0 | 7 | 29).then_some("acted")))
            .collect();
        let chosen = frame_sample(&frames, 12);
        assert!(chosen.len() <= 12, "{chosen:?}");
        for action in [0, 7, 29] {
            assert!(chosen.contains(&action), "{chosen:?} misses {action}");
        }
        assert!(
            chosen.windows(2).all(|pair| pair[0] < pair[1]),
            "{chosen:?}"
        );
    }

    #[test]
    fn a_run_with_more_actions_than_budget_still_spans_first_to_last() {
        let frames: Vec<PlayFrame> = (0..40).map(|n| wait_frame(n, Some("acted"))).collect();
        let chosen = frame_sample(&frames, 12);
        assert_eq!(chosen.len(), 12);
        assert_eq!(chosen.first(), Some(&0));
        assert_eq!(chosen.last(), Some(&39));
    }

    #[test]
    fn play_requires_a_script_and_refuses_a_bad_one_by_name() {
        let root = project("play-args");
        assert!(call("dx_play", &json!({ "path": "guide.dx" }), &root)
            .unwrap_err()
            .contains("`script` is required"));
        let error = call(
            "dx_play",
            &json!({ "path": "guide.dx", "script": "levitate" }),
            &root,
        )
        .expect_err("should refuse");
        assert!(error.contains("levitate"), "{error}");
    }

    #[test]
    fn play_returns_annotated_frames_from_a_real_browser() {
        if doc_shot::browser::find().is_none() {
            return;
        }
        let root = project("play");
        let items = call(
            "dx_play",
            &json!({ "path": "guide.dx", "script": "wait 150ms; key PageDown" }),
            &root,
        )
        .expect("play");
        let body = text_of(&items);
        assert!(body.contains("frames over"), "{body}");
        assert!(body.contains("key PageDown"), "{body}");
        assert!(
            items.iter().any(|item| item["type"] == "image"),
            "a play must return pictures"
        );
    }

    /// The read-side HMR: approved code whose recorded output is stale re-runs before
    /// the page is rendered, so a read always shows live output without a dx_run first.
    #[test]
    fn a_read_refreshes_approved_stale_output_before_rendering() {
        let root = project("read-refresh");
        let cache = root.join("cache");
        // Approve this exact code once, through a run of a sibling document.
        workspace::write_text(
            &root.join("approved.dx"),
            "::code id=hi lang=bash run\necho hmr-live\n::end\n",
        )
        .expect("seed");
        run_in(
            &json!({ "path": "approved.dx", "approve": true }),
            &root,
            cache.clone(),
        )
        .expect("approve");

        // The same approved code, no output recorded yet: stale by definition.
        workspace::write_text(
            &root.join("stale.dx"),
            "::code id=hi lang=bash run\necho hmr-live\n::end\n",
        )
        .expect("seed");

        let items = read_in(&json!({ "path": "stale.dx" }), &root, &cache).expect("read");
        assert!(text_of(&items).contains("Refreshed stale output"));
        let saved = workspace::read(&root.join("stale.dx")).expect("resolve");
        assert!(saved.contains("::output"), "{saved}");
        assert!(saved.contains("hmr-live"), "{saved}");
    }

    /// The refresh saves through the store when the document lives there. This is the
    /// Self-Host field failure verbatim: a read of a stored document re-ran its approved
    /// stale block and saved the result as plain text over the pointer — the store went
    /// stale behind a working tree git saw as a giant diff.
    #[test]
    fn a_refresh_of_a_stored_document_keeps_its_pointer_and_freshens_the_store() {
        let root = project("read-refresh-pointer");
        let cache = root.join("cache");
        let source = "::code id=hi lang=bash run\necho pointer-live\n::end\n";
        workspace::write_text(&root.join("approved.dx"), source).expect("seed");
        run_in(
            &json!({ "path": "approved.dx", "approve": true }),
            &root,
            cache.clone(),
        )
        .expect("approve");

        let path = root.join("stored.dx");
        workspace::save(&path, &doc_core::format::parse(source)).expect("adopt");
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .starts_with("~ dx1 "),
            "the fixture must start as a pointer"
        );

        let items = read_in(&json!({ "path": "stored.dx" }), &root, &cache).expect("read");
        assert!(text_of(&items).contains("Refreshed stale output"));
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.starts_with("~ dx1 "),
            "the refresh demoted the pointer to plain text: {on_disk}"
        );
        let resolved = workspace::read(&path).expect("resolve");
        assert!(resolved.contains("pointer-live"), "{resolved}");
        assert!(resolved.contains("::output"), "{resolved}");
    }

    /// The refresh is a plain run, so the approval gate holds: unreviewed code renders
    /// its stale page and the read says so, instead of executing on a look.
    #[test]
    fn a_read_never_runs_unreviewed_code_and_says_so() {
        let root = project("read-gate");
        let source = "::code id=hi lang=bash run\necho mcp-read-sneaky\n::end\n";
        workspace::write_text(&root.join("handed.dx"), source).expect("seed");

        let items =
            read_in(&json!({ "path": "handed.dx" }), &root, &root.join("cache")).expect("read");
        assert!(text_of(&items).contains("await review"));
        assert_eq!(
            workspace::read(&root.join("handed.dx")).expect("resolve"),
            source,
            "a read must not write anything for unreviewed code"
        );
    }

    #[test]
    fn a_read_with_refresh_declined_renders_exactly_what_is_stored() {
        let root = project("read-no-refresh");
        let cache = root.join("cache");
        workspace::write_text(
            &root.join("quiet.dx"),
            "::code id=hi lang=bash run\necho untouched\n::end\n",
        )
        .expect("seed");
        run_in(
            &json!({ "path": "quiet.dx", "approve": true }),
            &root,
            cache.clone(),
        )
        .expect("approve");
        workspace::write_text(
            &root.join("copy.dx"),
            "::code id=hi lang=bash run\necho untouched\n::end\n",
        )
        .expect("seed");

        read_in(
            &json!({ "path": "copy.dx", "refresh": false }),
            &root,
            &cache,
        )
        .expect("read");
        assert!(
            !workspace::read(&root.join("copy.dx"))
                .expect("resolve")
                .contains("::output"),
            "refresh=false must leave the stored document alone"
        );
    }

    /// A text read is live by the same rule as a page read.
    #[test]
    fn source_refreshes_before_handing_over_the_text() {
        let root = project("source-refresh");
        let cache = root.join("cache");
        workspace::write_text(
            &root.join("first.dx"),
            "::code id=hi lang=bash run\necho text-live\n::end\n",
        )
        .expect("seed");
        run_in(
            &json!({ "path": "first.dx", "approve": true }),
            &root,
            cache.clone(),
        )
        .expect("approve");
        workspace::write_text(
            &root.join("second.dx"),
            "::code id=hi lang=bash run\necho text-live\n::end\n",
        )
        .expect("seed");

        let items = source_in(&json!({ "path": "second.dx" }), &root, &cache).expect("source");
        let body = text_of(&items);
        assert!(body.contains("Refreshed stale output"), "{body}");
        assert!(body.contains("text-live"), "{body}");
    }

    /// Editing runnable code runs it at once — the edit is the review, exactly as the
    /// editing surface runs a field the moment it closes — so the output is never stale.
    #[test]
    fn editing_runnable_code_runs_it_immediately() {
        let root = project("edit-run");
        workspace::write_text(
            &root.join("live.dx"),
            "::code id=hi lang=bash run\necho before\n::end\n",
        )
        .expect("seed");

        let items = edit_in(
            &json!({ "path": "live.dx", "block": "hi", "text": "echo edited-live" }),
            &root,
            root.join("cache"),
        )
        .expect("edit");
        let body = text_of(&items);
        assert!(body.contains("Updated `hi`"), "{body}");
        assert!(body.contains("\"allSucceeded\": true"), "{body}");

        let saved = workspace::read(&root.join("live.dx")).expect("resolve");
        assert!(saved.contains("edited-live"), "{saved}");
        assert!(saved.contains("::output"), "{saved}");
    }

    #[test]
    fn editing_runnable_code_with_run_declined_only_edits() {
        let root = project("edit-no-run");
        workspace::write_text(
            &root.join("later.dx"),
            "::code id=hi lang=bash run\necho before\n::end\n",
        )
        .expect("seed");

        edit_in(
            &json!({ "path": "later.dx", "block": "hi", "text": "echo not-yet", "run": false }),
            &root,
            root.join("cache"),
        )
        .expect("edit");
        let saved = workspace::read(&root.join("later.dx")).expect("resolve");
        assert!(saved.contains("echo not-yet"), "{saved}");
        assert!(!saved.contains("::output"), "{saved}");
    }

    #[test]
    fn index_scaffolds_a_map_and_keeps_an_existing_one() {
        let root = project("index");
        std::fs::create_dir_all(root.join("src")).expect("dirs");
        std::fs::write(root.join("src/main.rs"), "fn main() {}").expect("file");

        let items = call("dx_index", &json!({}), &root).expect("index");
        assert!(text_of(&items).contains("Read the whole index now"));
        let text = workspace::read(&root.join("index.dx")).expect("resolve");
        assert!(text.contains("TODO"), "{text}");
        assert!(text.contains("src/"), "{text}");

        let refused = call("dx_index", &json!({}), &root).expect_err("should refuse");
        assert!(refused.contains("force"), "{refused}");
        call("dx_index", &json!({ "force": true }), &root).expect("forced");
    }

    #[test]
    fn a_missing_required_argument_is_a_clear_error() {
        let root = project("missing-args");
        assert!(call("dx_read", &json!({}), &root)
            .unwrap_err()
            .contains("`path` is required"));
        assert!(call("dx_search", &json!({}), &root)
            .unwrap_err()
            .contains("`query` is required"));
    }

    #[test]
    fn an_unknown_tool_is_rejected_by_name() {
        let root = project("unknown");
        assert!(call("dx_nope", &json!({}), &root)
            .unwrap_err()
            .contains("dx_nope"));
    }

    #[test]
    fn relative_paths_resolve_against_the_workspace_root() {
        let root = project("resolve");
        assert_eq!(resolve("a.dx", &root), root.join("a.dx"));
        assert_eq!(resolve("/abs/a.dx", &root), PathBuf::from("/abs/a.dx"));
    }

    /// Test that MCP reads respect external mutations to a document.
    /// This reproduces report-871d930c: dx_source reads a document, external code
    /// removes blocks B and C, then dx_edit modifies block A — the removed blocks should
    /// NOT be resurrected when the document is saved back.
    #[test]
    fn dx_edit_respects_mutations_made_after_dx_source() {
        use crate::args::Args;
        use crate::commands::edit;

        let root = project("stale-cache");
        let doc_path = root.join("doc.dx");
        let doc_str = doc_path.to_string_lossy().into_owned();

        // Create a document with blocks A, B, C
        workspace::write_text(
            &doc_path,
            "::heading level=1 id=A\nA\n::end\n\n::paragraph id=B\nB content\n::end\n\n::paragraph id=C\nC content\n::end\n",
        )
        .expect("seed");

        // Simulate dx_source: read the document through MCP
        let _original =
            call("dx_source", &json!({ "path": "doc.dx" }), &root).expect("read original");

        // Simulate external mutation: remove blocks B and C using CLI remove command
        // (This is done outside the MCP server, so the MCP cache, if any, won't see it)
        fn make_args(tokens: &[&str]) -> Args {
            Args::parse(&tokens.iter().map(|t| (*t).to_string()).collect::<Vec<_>>())
        }

        edit::run_remove(&make_args(&[&doc_str, "B"])).expect("remove B");
        edit::run_remove(&make_args(&[&doc_str, "C"])).expect("remove C");

        // Verify that B and C are gone
        let after_remove = workspace::read(&doc_path).expect("read after remove");
        assert!(
            !after_remove.contains("id=B"),
            "B should be removed: {}",
            after_remove
        );
        assert!(
            !after_remove.contains("id=C"),
            "C should be removed: {}",
            after_remove
        );

        // Now simulate dx_edit by editing block A through MCP
        call(
            "dx_edit",
            &json!({ "path": "doc.dx", "block": "A", "replace": "A", "with": "A_edited" }),
            &root,
        )
        .expect("edit A");

        // Verify that B and C are still gone (not resurrected by the edit)
        let final_doc = workspace::read(&doc_path).expect("read final");
        assert!(
            final_doc.contains("A_edited"),
            "A should be edited: {}",
            final_doc
        );
        assert!(
            !final_doc.contains("id=B"),
            "B should still be removed: {}",
            final_doc
        );
        assert!(
            !final_doc.contains("id=C"),
            "C should still be removed: {}",
            final_doc
        );
        assert!(
            !final_doc.contains("B content"),
            "B content should not exist: {}",
            final_doc
        );
        assert!(
            !final_doc.contains("C content"),
            "C content should not exist: {}",
            final_doc
        );
    }

    #[test]
    fn edit_by_replace_accepts_a_block_id_typed_in_another_case() {
        let root = project("edit-id-case");
        workspace::write_text(
            &root.join("doc.dx"),
            "::paragraph id=para\nThe original body.\n::end\n",
        )
        .expect("seed");
        let items = call(
            "dx_edit",
            &json!({ "path": "doc.dx", "block": "PARA", "replace": "original", "with": "new" }),
            &root,
        )
        .expect("edit with an upper-case id must be confirmed, not called unpersisted");
        assert!(text_of(&items).contains("Replaced 1 occurrence"));
        let saved = workspace::read(&root.join("doc.dx")).expect("resolve");
        assert!(saved.contains("The new body."), "{saved}");
    }

    #[test]
    fn edit_with_header_only_keeps_the_block_body() {
        let root = project("edit-header-only");
        workspace::write_text(
            &root.join("doc.dx"),
            "::paragraph id=para\nThe original body text.\n::end\n",
        )
        .expect("seed");

        let items = edit_in(
            &json!({ "path": "doc.dx", "block": "para", "header": "::code lang=python" }),
            &root,
            root.join("cache"),
        )
        .expect("edit");
        let body = text_of(&items);
        assert!(body.contains("Updated `para`"), "{body}");

        let saved = workspace::read(&root.join("doc.dx")).expect("resolve");
        assert!(
            saved.contains("::code id=para lang=python"),
            "header should be changed to code block: {}",
            saved
        );
        assert!(
            saved.contains("The original body text."),
            "body should be kept unchanged: {}",
            saved
        );
    }

    /// dx_sync reconciles workspace pointers after unresolved errors occur.
    #[test]
    fn dx_sync_reconciles_the_workspace() {
        let root = project("sync");
        // Create a simple workspace with a document
        workspace::write_text(&root.join("doc.dx"), "::paragraph\nContent\n::end\n").expect("seed");

        // Call dx_sync with no arguments (should use current directory)
        let items = call("dx_sync", &json!({}), &root).expect("sync");
        let report = text_of(&items);

        // The report should mention success or status
        assert!(
            report.contains("dx sync") || report.contains("reconcile"),
            "sync report should mention reconciliation: {}",
            report
        );
    }

    /// Two checkouts of one repository: a call naming a path inside the second must read and
    /// write the second's own store, and leave the first (the server's root) byte-identical.
    #[test]
    fn a_worktree_path_is_served_from_the_worktrees_own_store_never_the_server_root() {
        let base = std::env::temp_dir().join("dx-mcp-tests-worktree-store");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let base = std::fs::canonicalize(&base).expect("canonical base");
        let main = base.join("main");
        let second = base.join("b");
        std::fs::create_dir_all(main.join(".doc")).expect("marker");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&main)
                .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
                .args(args)
                .output()
                .is_ok_and(|out| out.status.success())
        };
        if !git(&["init", "-q", "-b", "main"]) {
            return; // No git on this machine; nothing to assert.
        }
        call(
            "dx_write",
            &json!({ "path": "index.dx", "content": "::heading level=1 id=top\nIndex\n::end\n" }),
            &main,
        )
        .expect("seed the main checkout");
        assert!(git(&["add", "-A"]) && git(&["commit", "-qm", "seed"]));
        assert!(git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "job",
            second.to_str().expect("utf8")
        ]));

        let pack = |root: &Path| std::fs::read(root.join(".doc/repo.dxcp")).expect("pack");
        let pointer = |root: &Path| std::fs::read(root.join("index.dx")).expect("pointer");
        let (pack_before, pointer_before) = (pack(&main), pointer(&main));

        let absolute = second.join("index.dx");
        call(
            "dx_append",
            &json!({ "path": absolute.to_str().expect("utf8"), "text": "Found in worktree B." }),
            &main,
        )
        .expect("append in the worktree");

        assert_eq!(
            pack(&main),
            pack_before,
            "the main checkout's pack was written"
        );
        assert_eq!(
            pointer(&main),
            pointer_before,
            "the main checkout's index.dx changed"
        );
        let seen = text_of(
            &call(
                "dx_source",
                &json!({ "path": absolute.to_str().expect("utf8") }),
                &main,
            )
            .expect("read B"),
        );
        assert!(seen.contains("Found in worktree B."), "{seen}");
        let in_main =
            text_of(&call("dx_source", &json!({ "path": "index.dx" }), &main).expect("read main"));
        assert!(!in_main.contains("Found in worktree B."), "{in_main}");

        // A relative path with `directory` resolves in the worktree.
        call(
            "dx_append",
            &json!({ "path": "index.dx", "directory": second.to_str().expect("utf8"),
                     "text": "Second line in B." }),
            &main,
        )
        .expect("append via directory");
        assert_eq!(pack(&main), pack_before);
        assert_eq!(pointer(&main), pointer_before);
        let seen = text_of(
            &call(
                "dx_source",
                &json!({ "path": absolute.to_str().expect("utf8") }),
                &main,
            )
            .expect("read B again"),
        );
        assert!(seen.contains("Second line in B."), "{seen}");

        // A relative path missing in the named directory but present under the root is refused,
        // naming both candidates, and writes nothing.
        let empty = base.join("elsewhere");
        std::fs::create_dir_all(&empty).expect("elsewhere");
        let refused = call(
            "dx_append",
            &json!({ "path": "index.dx", "directory": empty.to_str().expect("utf8"), "text": "x" }),
            &main,
        )
        .expect_err("ambiguous path must fail");
        assert!(
            refused.contains(&empty.display().to_string())
                && refused.contains(&main.display().to_string()),
            "{refused}"
        );
        assert_eq!(pointer(&main), pointer_before);
    }

    #[test]
    fn a_linked_worktree_is_its_own_workspace_root_even_without_a_doc_folder() {
        let base = std::env::temp_dir().join("dx-mcp-tests-worktree-root");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("main/.doc")).expect("main");
        let linked = base.join("main/.claude/worktrees/job");
        std::fs::create_dir_all(&linked).expect("linked");
        std::fs::write(linked.join(".git"), "gitdir: /elsewhere\n").expect("git file");
        let linked = std::fs::canonicalize(&linked).expect("canonical");
        assert_eq!(workspace::workspace_root(&linked.join("index.dx")), linked);
    }
}
