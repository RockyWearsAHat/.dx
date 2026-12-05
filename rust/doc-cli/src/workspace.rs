//! The resolver: turning a `.dx` path into the document it stands for.
//!
//! # A `.dx` file is a pointer, and this is what dereferences it
//! On disk a `.dx` file is a one-line stub carrying the digest of its content
//! ([`doc_store::stub`]). The content lives in the workspace store. Every read in the CLI and
//! the MCP server comes through here, and the contract is absolute: **the caller gets the
//! true document, always.** [`read`] tries the store, then the committed packs, and only
//! reports a failure when no source can produce the document — it never returns a pointer as
//! if it were content, and never returns nothing where content exists.
//!
//! # Reading has no side effects
//! Resolving never creates the database, never rewrites a stub, and never executes anything.
//! A workspace that has only stubs and a committed pack — a fresh clone — resolves straight
//! from the pack. Adoption of outside edits happens in [`sync`], which a caller asks for
//! explicitly, or as part of a [`save`].
//!
//! # Writing
//! [`save`] stores the document as chunks, rewrites its stub, and re-exports the packs, so
//! canonical form and the on-disk pointer are always what the store says they are.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use doc_core::format::parse;
use doc_core::model::Document;
use doc_core::resolve::Resolver;
use doc_store::{pack, stub, Stats, Store, StoreError, SyncReport};

/// Markers that identify a workspace root, in the order they are trusted.
const ROOT_MARKERS: &[&str] = &[".doc", ".git"];

/// A document and the path it was resolved from.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// Absolute path of the `.dx` file (the stub).
    pub path: PathBuf,
    /// Path relative to the workspace root, for display.
    pub relative: String,
    /// The resolved document.
    pub document: Document,
}

impl Loaded {
    /// The document's display title — the one derivation in [`Document::display_title`].
    #[must_use]
    pub fn title(&self) -> String {
        self.document.display_title(&self.relative)
    }
}

/// The workspace root governing `start`: the nearest ancestor holding `.doc` or `.git`.
///
/// Falls back to `start` itself (or its parent, when it is a file) so a document outside any
/// project still has a well-defined store beside it.
#[must_use]
pub fn workspace_root(start: &Path) -> PathBuf {
    let absolute = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let mut cursor: &Path = if absolute.is_dir() {
        &absolute
    } else {
        absolute.parent().unwrap_or(&absolute)
    };

    loop {
        // `.git` is a *file* in a linked worktree (`gitdir: …`), so existence, not `is_dir`,
        // is what marks a worktree's top level; otherwise a worktree without a checked-out
        // `.doc` resolves to the main checkout that contains it.
        if ROOT_MARKERS.iter().any(|marker| {
            let found = cursor.join(marker);
            if *marker == ".git" {
                found.exists()
            } else {
                found.is_dir()
            }
        }) {
            return cursor.to_path_buf();
        }
        match cursor.parent() {
            Some(parent) if parent != cursor => cursor = parent,
            _ => break,
        }
    }

    if absolute.is_dir() {
        absolute
    } else {
        absolute
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    }
}

/// The workspace-relative form of `path`, for keying the store.
fn relative_of(root: &Path, path: &Path) -> String {
    let absolute = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let trimmed = absolute.strip_prefix(root).unwrap_or(&absolute);
    stub::normalize_path(&trimmed.to_string_lossy())
        .unwrap_or_else(|| trimmed.to_string_lossy().into_owned())
}

/// Open the workspace store at `root`, creating it if needed.
///
/// Use this for writes. Reads should prefer [`open_existing`] so that resolving a document
/// never brings a database into being.
pub fn open_store(root: &Path) -> Result<Store, String> {
    Store::open(root).map_err(|error| error.to_string())
}

/// Open the store only if it has already been built, so reads create nothing.
///
/// A store on a medium this process cannot write — a read-only checkout, a build
/// sandbox — still answers: it opens without the ability to write. A store that will not
/// open either way is an error, never "no store" — falling through to the packs would
/// quietly answer from a stale copy while the true store sits broken.
///
/// An index written by an *older* dx is the one case that is not an error and not a store:
/// opening it would migrate it, and migrating rebuilds the derived tables — a read that
/// silently rewrites the index is exactly what this project says reading never does. The
/// packs carry the content, so the read falls through to them and the next write (or
/// `dx sync`) does the upgrade, deliberately.
fn open_existing(root: &Path) -> Result<Option<Store>, String> {
    if !root.join(".doc").join("index.db").exists() {
        return Ok(None);
    }
    if doc_store::stale_index(root).map_err(|error| error.to_string())? {
        return Ok(None);
    }
    match Store::open(root) {
        Ok(store) => Ok(Some(store)),
        Err(writable_error) => Store::open_read_only(root).map(Some).map_err(|_| {
            format!(
                "the store at {} exists but would not open: {writable_error}",
                root.join(".doc").display()
            )
        }),
    }
}

/// Read the canonical source of the document at `path`, or `-` for standard input.
///
/// Resolution order, stopping at the first that answers:
/// 1. Plain document text sitting on disk — something other than `dx` wrote it, and it is the
///    newest truth. Returned as found, so an external edit is never lost or second-guessed.
/// 2. The store, when the file is a stub.
/// 3. The committed packs, for a workspace whose index has not been built yet.
///
/// A stub nothing can resolve is an error that says what to run, never an empty document.
pub fn read(path: &Path) -> Result<String, String> {
    if path == Path::new("-") {
        let mut buffer = String::new();
        return std::io::stdin()
            .read_to_string(&mut buffer)
            .map(|_| buffer)
            .map_err(|error| format!("could not read standard input: {error}"));
    }
    Sources::open(&workspace_root(path))?.source(path)
}

/// The one sentence dx says about a `.dx` file a merge left half-resolved.
///
/// # Why a read refuses instead of answering
/// What git writes into a conflicted path is not DOCSRC. It is the two sides interleaved with
/// `<<<<<<<` / `=======` / `>>>>>>>` lines, and [`parse`] has no choice but to read those lines
/// as prose: it invents a block per marker, re-numbers the ids of the real blocks around them
/// so one document reports `intro` *and* `intro-2`, and turns `>>>>>>> theirs` into a quote
/// block one `>` shorter than the line git wrote. Every one of those is a plausible answer to
/// "what does this document say", and all of them are wrong.
///
/// The consequence was not cosmetic. A block edit reads, changes the block it was given, and
/// saves — so an edit addressed at an id the *conflict* invented adopted the marker lines as a
/// real document, replaced git's conflicted file with a pointer to it, and dropped the other
/// side, all while `git status` still called the path unmerged. One tool call, and the branch
/// that was being merged in was gone.
///
/// So the resolver refuses, which costs nothing a caller wanted: there is no correct document
/// to hand back yet. [`doc_store::Store::sync`] already refused to *adopt* such a file for the
/// same reason; this is that rule reaching the read side, so a file dx will not store is also a
/// file dx will not parse.
///
/// # What still answers
/// The two routes whose job is the exact characters rather than the document: `dx textconv`
/// (git's diff driver, which must show the conflict) and `dx_source`, an agent's only window
/// onto the file it has to resolve. Both hand the file back as it stands.
#[must_use]
pub fn half_merged(path: &Path) -> String {
    format!(
        "{} is a merge git could not finish: it still has <<<<<<< ======= >>>>>>> lines, so it \
         is not a document yet and reading it as one would invent blocks and drop a side. Open \
         it, keep the words you want, delete the marker lines, then run `dx sync` — it adopts \
         the file the moment the markers are gone. `dx textconv {}` shows it exactly as it \
         stands.",
        path.display(),
        path.display()
    )
}

/// The text of `path` when a merge left it half-resolved, and [`None`] otherwise.
///
/// This is the window [`half_merged`] promises: a caller that must show the conflict rather
/// than the document asks here first and hands the answer over verbatim. A pointer is never
/// half-merged — the merge driver writes a pointer only when it produced a document, and the
/// store refuses to hold anything else — so only plain text on disk is examined.
#[must_use]
pub fn half_merged_text(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    (!stub::is_stub(&text) && doc_core::merge::has_conflict_markers(&text)).then_some(text)
}

/// A workspace's content, opened once: the store, and the packs behind it.
///
/// One document resolved on its own is one store open, and that is fine. A *listing* resolves
/// every document in the tree, and opening SQLite per document is most of what `dx ls` and
/// `dx search` spend — a quarter of a search's wall clock here, for nineteen documents. The
/// packs are worse: reading one decodes the whole file, so falling back to them per document
/// is quadratic in a workspace with no index at all.
///
/// So both are opened at most once and shared. The resolution order is [`read`]'s and is
/// stated there; this type is where it is implemented, so there is one answer to "what is the
/// text of this document" rather than a fast one and a careful one.
struct Sources {
    root: PathBuf,
    store: Option<Store>,
    /// Filled on the first pointer the store cannot answer, and never if it always can.
    packs: std::cell::OnceCell<BTreeMap<String, String>>,
}

impl Sources {
    /// Open the store for the workspace at `root`, if it has one.
    fn open(root: &Path) -> Result<Self, String> {
        Ok(Self {
            root: root.to_path_buf(),
            store: open_existing(root)?,
            packs: std::cell::OnceCell::new(),
        })
    }

    /// The canonical source of the document at `path` — see [`read`] for the order.
    fn source(&self, path: &Path) -> Result<String, String> {
        let on_disk = fs::read_to_string(path).ok();
        let is_pointer = on_disk.as_deref().is_some_and(stub::is_stub);
        // What the file actually names, read before the text is given away below.
        let named = on_disk.as_deref().and_then(stub::digest_in);

        if let Some(text) = on_disk {
            if !is_pointer {
                // Plain text a merge left unfinished is not a document, and parsing it as one
                // is how a side gets thrown away — see [`half_merged`].
                if doc_core::merge::has_conflict_markers(&text) {
                    return Err(half_merged(path));
                }
                return Ok(text);
            }
        }

        let relative = relative_of(&self.root, path);
        // Every source is held to the digest the file names. The store is keyed by path, so
        // it answers for this document even when it holds a *different* version of it — and a
        // git operation moves a pointer without telling the index: a merge writes the merged
        // pack and the merged stub and deliberately writes no store, so between the merge and
        // the next `dx sync` the index still holds whatever version this branch happened to
        // have. Handing that back would be the resolver answering with a document the file
        // does not name, which is the one thing it must never do. So the packs — which the
        // merge did rewrite — get their turn, and a disagreement is a sentence, never a
        // plausible wrong answer.
        let names_it = |source: &str| named.as_ref().is_none_or(|d| stub::digest_of(source) == *d);

        if let Some(store) = &self.store {
            match store.source(&relative) {
                Ok(source) if names_it(&source) => return Ok(source),
                // A version of this document, but not this one: the packs may have it.
                Ok(_) => {}
                // Not in the index yet: fall through to the packs.
                Err(StoreError::NotFound(_)) => {}
                Err(error) => return Err(error.to_string()),
            }
        }

        match self.packed()?.get(&relative) {
            Some(source) if names_it(source) => Ok(source.clone()),
            Some(_) => Err(format!(
                "{} names version {}, and neither this workspace's store nor its packs holds \
                 that version — they hold a different one. Run `dx sync` (dx_sync from an agent) \
                 to reconcile them, or restore .doc/repo.dxcp",
                path.display(),
                named.unwrap_or_default()
            )),
            None if is_pointer => Err(format!(
                "{} is a dx pointer, but its content is not in this workspace's store or packs; \
                 run `dx sync` (dx_sync from an agent) to rebuild from .doc/, or restore \
                 .doc/repo.dxcp",
                path.display()
            )),
            // The plain "no such file" case, and the one a person hits most: say what is
            // missing and what makes it exist, rather than restating the path back.
            None if !path.exists() => {
                // A tracked file this sparse worktree has not checked out: git has its text.
                // `relative` is the store key (it gained `.dx`), so ask with the plain path.
                let plain = fs::canonicalize(path)
                    .unwrap_or_else(|_| path.to_path_buf())
                    .strip_prefix(&self.root)
                    .map(|rest| rest.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                if let Some(text) = not_checked_out_text(&self.root, &plain) {
                    return Ok(text);
                }
                Err(format!(
                    "no file at {}; `dx ls` lists the documents in this project, and \
                     `dx new {}` creates one",
                    path.display(),
                    path.display()
                ))
            }
            None => Err(format!(
                "could not read {} — it exists but is not text this dx can read",
                path.display()
            )),
        }
    }

    /// Every document the packs carry, decoded once.
    fn packed(&self) -> Result<&BTreeMap<String, String>, String> {
        if let Some(loaded) = self.packs.get() {
            return Ok(loaded);
        }
        let loaded = pack::load_all(&self.root).map_err(|error| error.to_string())?;
        Ok(self.packs.get_or_init(|| loaded))
    }

    /// The document at `path`, parsed, with the paths a caller reports it by.
    fn load(&self, path: &Path) -> Result<Loaded, String> {
        Ok(Loaded {
            relative: relative_of(&self.root, path),
            path: path.to_path_buf(),
            document: parse(&self.source(path)?),
        })
    }
}

/// Resolve whatever a `.dx` file *contains*, without trusting where it sits.
///
/// This is what git's diff driver needs. Git extracts a blob to a throwaway temporary file and
/// runs `textconv` on that, so the path carries no information — the digest written inside the
/// pointer is the only usable key. Because the store keeps a manifest for every version it has
/// ever held, this resolves historical revisions too, which is what makes `git log -p` and
/// `git show` render documents rather than digests.
///
/// `search_from` is where the workspace is looked for (git runs the driver from the top of the
/// worktree). Plain document text passes straight through unchanged.
pub fn resolve_contents(text: &str, search_from: &Path) -> Result<String, String> {
    resolve_contents_impl(text, search_from, false)
}

/// Resolve a document's contents, returning a placeholder on missing versions instead of an error.
///
/// This is what textconv (git's diff driver) needs. Textconv must exit 0 even when the version
/// is unavailable, or `git diff` becomes unusable. A placeholder message allows `git diff` to
/// still work on historical revisions whose packs were smaller.
pub fn resolve_contents_for_textconv(text: &str, search_from: &Path) -> Result<String, String> {
    resolve_contents_impl(text, search_from, true)
}

/// Implementation of resolve_contents, parametrized by whether to emit a placeholder on missing.
fn resolve_contents_impl(
    text: &str,
    search_from: &Path,
    placeholder_on_missing: bool,
) -> Result<String, String> {
    let Some(digest) = stub::digest_in(text) else {
        return Ok(text.to_string());
    };

    let root = workspace_root(search_from);
    if let Some(store) = open_existing(&root)? {
        if let Some(source) = store
            .source_of_version(&digest)
            .map_err(|error| error.to_string())?
        {
            return Ok(source);
        }
    }

    // No index, or a version it never held: the packs still carry the current one.
    for source in pack::load_all(&root)
        .map_err(|error| error.to_string())?
        .into_values()
    {
        if stub::digest_of(&source) == digest {
            return Ok(source);
        }
    }

    if placeholder_on_missing {
        // Textconv must exit 0 even when the version is unavailable, or `git diff` becomes
        // unusable on historical revisions. Return a placeholder that names what version was
        // sought, so the user can still see something went wrong.
        Ok(format!(
            "~ {digest}\n\
             (unavailable: this version exists as a pointer in this git revision but is not \
             available in .doc/repo.dxcp or the store; the content may have been pruned during \
             a pack rewrite, or may only exist in an older commit. Run `git show <revision>:.doc/repo.dxcp` \
             to inspect the pack from that revision, or `git log -p` on the .dx file to see \
             versions git still carries.)\n"
        ))
    } else {
        Err(format!(
            "this dx pointer names version {digest}, which is not in {}'s store or packs; \
             run `dx sync` (dx_sync from an agent) there, or restore .doc/repo.dxcp",
            root.display()
        ))
    }
}

/// The CLI's [`Resolver`]: a document's own folder on disk.
///
/// Both `file` and `document` resolve `.dx` pointers to their true content through
/// [`read`], so every reference in the document gets the actual text it refers to, never
/// a pointer. The path law lives in `doc_core::resolve` — by the time a path reaches this
/// struct it is already relative and downward — so this is transport, nothing more.
/// The contract the resolver enforces is absolute: a caller gets the true document,
/// always, and a pointer never passes off as content.
pub struct FolderResolver {
    /// The folder the document lives in; every reference is joined under it.
    folder: PathBuf,
}

/// The resolver for references made by the document at `path`.
#[must_use]
pub fn resolver_for(path: &Path) -> FolderResolver {
    FolderResolver {
        folder: document_dir(path),
    }
}

impl Resolver for FolderResolver {
    /// Read a file the document references, resolving `.dx` pointers to their true content.
    ///
    /// For `.dx` files (pointers), this resolves the pointer through the workspace store
    /// or packs, exactly as every other read does — the caller never sees a pointer where
    /// a document belongs. For ordinary files, this returns the file's text as-is. See
    /// [`read`] for the resolution order.
    fn file(&self, path: &str) -> Option<String> {
        read(&self.folder.join(path)).ok()
    }

    /// Read a document (alias for `file`, for compatibility with the `Resolver` trait).
    fn document(&self, path: &str) -> Option<String> {
        read(&self.folder.join(path)).ok()
    }

    fn binary(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(self.folder.join(path)).ok()
    }

    /// Every answer is a file under the folder, or the workspace store beside it.
    fn on_disk(&self) -> bool {
        true
    }

    fn files_under(&self, path: &str) -> Option<Vec<(String, String)>> {
        let root = self.folder.join(path);
        if !root.is_dir() {
            return None;
        }
        let mut files = Vec::new();
        let own_folder = path == ".";
        let prefix = if own_folder { "" } else { path };
        collect_tree(&root, prefix, own_folder, &mut files);
        files.sort();
        Some(files)
    }
}

/// Gather every file under `dir` into `files` as `(path, content)` pairs, `prefix`
/// carrying the path back to the document's folder. Hidden entries and regenerated build
/// caches (`target`, `node_modules`) are skipped — the contract [`Resolver::files_under`]
/// states. Unreadable entries are skipped rather than failed: a vanished file simply
/// stops contributing to the fingerprint, which is itself a change.
///
/// A text file contributes its exact text; a binary file contributes its bytes' digest.
/// It must never contribute *lossy* text: two different builds of a binary differ mostly
/// inside invalid-UTF-8 runs that lossy conversion collapses to identical replacement
/// characters — which is how a rebuilt wasm engine once slipped past a gate that
/// declared its folder with `reads=`.
///
/// `skip_documents` (a `reads=.`, the document's own folder) leaves `.dx` files out: the
/// gate's own document is one of them, and every output a run folds into it would stale it.
fn collect_tree(dir: &Path, prefix: &str, skip_documents: bool, files: &mut Vec<(String, String)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let held = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if path.is_dir() {
            if name != "target" && name != "node_modules" {
                collect_tree(&path, &held, skip_documents, files);
            }
        } else if skip_documents && name.ends_with(".dx") {
            // Named as a file when a gate reads one: see `Resolver::files_under`.
        } else if let Ok(bytes) = fs::read(&path) {
            let content = String::from_utf8(bytes)
                .unwrap_or_else(|raw| doc_core::digest::sha256_hex(raw.as_bytes()));
            files.push((held, content));
        }
    }
}

/// Read and resolve the document at `path`.
pub fn load(path: &Path) -> Result<Loaded, String> {
    let source = read(path)?;
    let root = workspace_root(path);
    Ok(Loaded {
        relative: relative_of(&root, path),
        path: path.to_path_buf(),
        document: parse(&source),
    })
}

/// Fill an index a workspace has not built yet from the packs committed beside it.
///
/// A fresh clone and a new `git worktree` arrive the same way: `.doc/repo.dxcp` is there
/// because it is committed, and `.doc/index.db` is not because it never is. The first write
/// into such a workspace was the moment the loss happened. The store came into being empty,
/// took the one document being saved, and exported the packs from what it held — which was
/// that document alone. Every other document's pointer then named content the pack no longer
/// carried, and the older versions the pack keeps so `git diff` can show a pointer's history
/// went with them. The export guard ([`StoreError::WouldLose`]) caught the case where another
/// `.dx` file was standing in the tree and refused the write, which is right, and is still a
/// stop sign in front of somebody doing ordinary work in a worktree they just made.
///
/// So the write path restores first. This is [`Store::sync`]'s own fresh-clone rule, run at
/// the moment it is needed instead of waiting for a person to know to run it. It fires only
/// when there is no index at all — a workspace that has one is already the authority — and it
/// is on the write path only, so resolving a pointer still brings no database into being.
fn ensure_store_ready(root: &Path) -> Result<(), String> {
    if root.join(".doc").join("index.db").exists() {
        return Ok(());
    }
    let (repo, local) = pack::paths(root);
    if !repo.exists() && !local.exists() {
        return Ok(());
    }
    let mut store = open_store(root)?;
    store.sync().map(|_| ()).map_err(|error| error.to_string())
}

/// Store `document` at `path`: chunks into the store, pointer onto disk, packs re-exported.
///
/// Writing a document is also the moment the repository is taught to handle one, so this is
/// where [`ensure_git_ready`](crate::commands::store::ensure_git_ready) runs: a checkout
/// nobody prepared by hand still diffs and merges its documents. It writes configuration and
/// two text files, never git's index, and is a no-op every time after the first.
/// [`ensure_store_ready`] runs beside it for the same reason, and states why.
pub fn save(path: &Path, document: &Document) -> Result<(), String> {
    let root = workspace_root(path);
    let relative = relative_of(&root, path);
    let _ = crate::commands::store::ensure_git_ready(&root);
    ensure_store_ready(&root)?;
    let mut store = open_store(&root)?;
    let saved = store
        .save(&relative, document)
        .map(|_| ())
        .map_err(|error| error.to_string());
    // A stale pointer elsewhere never blocks this write; it is kept and named instead.
    for warning in store.take_warnings() {
        eprintln!("{warning}");
    }
    saved
}

/// Save a document whose new content arrived as source text — a run's report, a format
/// pass — keeping the storage form the file already has.
///
/// A pointer file's content goes to the store and the pointer stays a pointer; plain text
/// is rewritten as plain text, and no store is brought into being for it. Whether a
/// document lives in the store was decided by whoever adopted it (`dx sync`, `dx_write`,
/// `dx_edit`), and refreshing its output is not that decision. Writing a stored document
/// out as resolved text — which is what routing these saves through [`write_text`] did —
/// left the store stale behind a working tree full of text git saw as a giant diff, and
/// the next `dx sync` would have adopted that text *back*, silently rewinding anything
/// saved to the store in between.
///
/// # Errors
/// Returns a sentence when neither the store nor the file could take the save.
pub fn save_source(path: &Path, source: &str) -> Result<(), String> {
    let is_pointer = fs::read_to_string(path)
        .ok()
        .is_some_and(|text| stub::is_stub(&text));
    if is_pointer {
        save(path, &parse(source))
    } else {
        write_text(path, source)
    }
}

/// Save what a run produced, but only onto the document the run read.
///
/// A run reads the source, executes (possibly for a long while, or not at all when the
/// platform has no sandbox), then saves a copy built from what it read. If the document
/// was edited in between, that copy is stale and saving it would silently revert the edit.
/// So the source is read again first: when it is no longer the text the run started from,
/// nothing is written and the sentence says so.
///
/// # Errors
/// Returns a sentence when the document changed during the run, or cannot be read or saved.
pub fn save_run_result(path: &Path, ran_against: &str, result: &str) -> Result<(), String> {
    if read(path)? != ran_against {
        return Err(format!(
            "{} changed while the run was in progress, so its result was not saved (saving it \
             would revert that edit); run again",
            path.display()
        ));
    }
    save_source(path, result)
}

/// Write raw text to `path`, creating parent directories as needed.
///
/// This is the escape hatch for output that is *not* a document — a rendered HTML page, a
/// screenshot, a report redirected by `--out`. Documents go through [`save`] (block edits)
/// or [`save_source`] (whole-source rewrites that must keep the file's storage form).
pub fn write_text(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
    }
    fs::write(path, text).map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// One sentence per `::image` in `document` whose local file already exceeds the embed
/// limit — said at save time, so the writer hears about the bound now instead of the
/// reader meeting hydration's refusal at render. A file that does not exist yet (a run
/// will produce it) earns no warning; hydration has its own sentence for a missing file.
#[must_use]
pub fn oversized_image_warnings(document: &Document, path: &Path) -> Vec<String> {
    let dir = document_dir(path);
    document
        .blocks
        .iter()
        .filter(|block| block.kind == "image")
        .filter_map(|block| {
            let relative = doc_core::resolve::confined(&block.src)?;
            let bytes = fs::metadata(dir.join(relative)).ok()?.len() as usize;
            (bytes > doc_core::resolve::MAX_IMAGE_BYTES).then(|| {
                format!(
                    "note: image `{}` names {} — {bytes} bytes against the {} byte embed \
                     limit, so the render will refuse to embed it. Export a smaller \
                     capture (`dx png --scale 1` stays within it).",
                    block.id,
                    block.src,
                    doc_core::resolve::MAX_IMAGE_BYTES
                )
            })
        })
        .collect()
}

/// The directory a document lives in, used as the working directory for its code blocks.
#[must_use]
pub fn document_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// How far back through the committed pack's history a repair looks for a lost document.
///
/// Every revision costs one `git cat-file` and one pack decode, and the walk stops the moment
/// every wanted digest is accounted for — so the bound only bites when the content genuinely
/// is not there. A pointer older than this many pack commits is one `git log` away by hand,
/// and the message a failed sync prints says so.
const HISTORY_DEPTH: usize = 200;

/// Reconcile the workspace at `root`: adopt plain-text documents, restore stubs from packs,
/// and collect unreferenced chunks.
///
/// # Handling merge conflicts
///
/// When a merge leaves `.dx` files with conflict markers (from concurrent editing), this function
/// detects them using `doc_core::merge::has_conflict_markers()` and reports them in the
/// `conflicted` list of the returned report from the store's sync. Conflicted files are not
/// adopted into the store — they stay as plain text with markers until the user resolves them by
/// removing the `<<<<<<< ours / ======= / >>>>>>> theirs` lines. Running `dx sync` again after
/// resolving the markers then adopts the document.
///
/// When two agents edit the same document in concurrent branches:
/// - The merge of `.doc/repo.dxcp` embeds conflict markers in the document source
/// - The merge of the `.dx` pointer file also conflicts (different digest hashes)
/// - The merge driver (see `merge.rs`) handles both independently but consistently
/// - The user must manually resolve the conflict in the `.dx` file
/// - Once resolved, `dx sync` adopts it into the store
///
/// A pointer that nothing on this machine can resolve is looked for in the committed pack as
/// *git* still has it, before the reconcile runs — see [`recover_from_history`]. Recovered
/// documents are written back as plain text, so the reconcile adopts them by its ordinary
/// path and reports them as adopted.
///
/// **Handling merge conflicts**: When `git merge` completes a merge of `.doc/repo.dxcp`
/// (from concurrent edits by two agents), the merge driver may produce conflicted documents
/// with embedded conflict markers (`<<<<<<<`, `=======`, `>>>>>>>`). The sync function detects
/// these markers via `has_conflict_markers()` and reports such documents in the sync report
/// but refuses to adopt them into the index. The user must manually resolve the conflicts by
/// editing the document to remove the markers (choosing one branch or manually merging both),
/// then run `dx sync` again to adopt the resolved version. This ensures conflicted content is
/// never silently ingested into the workspace.
pub fn sync(root: &Path) -> Result<SyncReport, String> {
    let _ = crate::commands::store::ensure_git_ready(root);
    recover_from_history(root);
    open_store(root)?.sync().map_err(|error| error.to_string())
}

/// Restore pointers nothing holds any more from an older revision of the committed pack.
///
/// The stub and the pack are two files, and git will happily move one without the other: a
/// `git checkout -- .doc/repo.dxcp` to unblock a merge, a reset that took the store back and
/// left an edited pointer where it was. What is left is a pointer naming a version no pack on
/// this machine carries — a state git calls clean and only dx can see is not.
///
/// It is nearly always recoverable, because the pack is committed and git keeps every version
/// of it. This walks the pack's own history newest-first, decodes each revision, and writes
/// back any document whose digest a stranded pointer names. Recovery is by digest, so it does
/// not matter which commit, which branch, or what the document was called then.
///
/// Best effort throughout: a repository with no git, no history, or no answer leaves the
/// pointer exactly as it was, and the reconcile reports it UNRESOLVED as before. Nothing here
/// can make a workspace worse — a document is only ever written where a pointer already asked
/// for precisely that content.
fn recover_from_history(root: &Path) {
    let Ok(listing) = load_all(root) else {
        return;
    };
    // What each stranded pointer asks for, paired with the file that asks.
    let mut wanted: Vec<(String, PathBuf)> = Vec::new();
    for (relative, _) in &listing.unresolved {
        let path = root.join(relative);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(digest) = stub::digest_in(&text) {
            wanted.push((digest, path));
        }
    }
    if wanted.is_empty() {
        return;
    }

    for revision in pack_revisions(root) {
        let Some(bytes) = crate::commands::merge::pack_blob(root, &revision) else {
            continue;
        };
        let Ok(documents) = pack::decode(&bytes, &revision) else {
            continue;
        };
        for (_, source) in documents {
            let found = stub::digest_of(&source);
            wanted.retain(|(digest, path)| {
                // The pointer already names this exact content, so writing it is restoring
                // the file to what it always claimed to be.
                *digest != found || fs::write(path, &source).is_err()
            });
        }
        if wanted.is_empty() {
            return;
        }
    }
}

/// The commits that touched the committed pack, newest first, capped at [`HISTORY_DEPTH`].
///
/// Every ref, not this branch's history: a pointer is stranded exactly when the two files git
/// moves independently came apart, and the branch that still carries the content is as often
/// as not one this checkout is not standing on. The merge driver needs the same list for the
/// same reason and states it at length — [`crate::commands::merge::pack_history`] is the one
/// answer to "which revisions of the pack can git still produce".
fn pack_revisions(root: &Path) -> Vec<String> {
    crate::commands::merge::pack_history(root, HISTORY_DEPTH)
}

/// What [`remove`] deleted, for the caller's report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    /// The store forgot the document: its row and stub went, chunks it no longer shares
    /// were collected, and the packs were rewritten so the deletion sticks.
    pub stored: bool,
    /// A file still on disk (a plain-text document nothing had adopted) was deleted.
    pub file: bool,
}

/// Delete the document at `path`, deliberately.
///
/// Deleting the pointer file and running `dx sync` prunes too, but that route reads as
/// repair; this one names the intent. The store forgets the document when it holds it, and
/// whatever file remains on disk is deleted either way. Version history (the manifests)
/// deliberately survives, exactly as a sync prune leaves it, so `git show` on an old commit
/// still renders the document; `git checkout` + `dx sync` restores it whole.
///
/// # Errors
/// Returns a sentence when there is nothing at `path` to remove, or when the store refuses.
pub fn remove(path: &Path) -> Result<Removed, String> {
    let root = workspace_root(path);
    let relative = relative_of(&root, path);

    let mut removed = Removed {
        stored: false,
        file: false,
    };
    if let Some(mut store) = open_existing(&root)? {
        match store.delete(&relative) {
            Ok(()) => removed.stored = true,
            Err(StoreError::NotFound(_)) => {}
            Err(error) => return Err(error.to_string()),
        }
    } else if pack::source(&root, &relative)
        .map_err(|error| error.to_string())?
        .is_some()
    {
        // A fresh clone: stubs and packs, no index. Deleting only the file would let the
        // next `dx sync` restore the document from the pack — build the store first so
        // the deletion registers there and the packs are rewritten without it.
        let mut store = open_store(&root)?;
        store.sync().map_err(|error| error.to_string())?;
        store.delete(&relative).map_err(|error| error.to_string())?;
        removed.stored = true;
    }
    // The store deletes the stub it wrote; anything still here is a plain-text document
    // (or a stub in a workspace with no index), and `rm` means: gone.
    if path.is_file() {
        fs::remove_file(path)
            .map_err(|error| format!("could not delete {}: {error}", path.display()))?;
        removed.file = true;
    }

    if removed.stored || removed.file {
        Ok(removed)
    } else {
        Err(format!(
            "nothing to remove: {} is not on disk and not in this workspace's store",
            path.display()
        ))
    }
}

/// Storage totals for the workspace at `root`.
pub fn stats(root: &Path) -> Result<Stats, String> {
    match open_existing(root)? {
        Some(store) => store.stats().map_err(|error| error.to_string()),
        None => Ok(Stats::default()),
    }
}

/// Find every `.dx` file under `root`, sorted by path.
#[must_use]
pub fn discover(root: &Path) -> Vec<PathBuf> {
    doc_store::discover_documents(root)
}

/// Every document a directory holds — and every one it holds that would not resolve.
///
/// The resolver's contract is "the caller gets the true document, always"; when it cannot,
/// the failure is part of the answer. A listing that silently dropped an unresolvable
/// document would hide exactly the thing its caller needs to hear about.
#[derive(Debug, Default)]
pub struct Listing {
    /// The resolved documents, sorted by workspace-relative path.
    pub documents: Vec<Loaded>,
    /// Documents that exist but did not resolve: each path with the error saying what to run.
    pub unresolved: Vec<(String, String)>,
}

/// The workspace-relative form of `directory`, `""` when it is the workspace root itself.
///
/// Not [`relative_of`]: that one keys *documents* and appends `.dx` to anything unnamed,
/// which would turn the scope `docs` into `docs.dx` and match nothing.
fn scope_of(root: &Path, directory: &Path) -> String {
    let absolute = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    absolute
        .strip_prefix(root)
        .map(|scoped| scoped.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

/// Whether the workspace-relative `path` sits under the workspace-relative `scope`
/// (`""` is the root: everything is in scope).
fn in_scope(path: &str, scope: &str) -> bool {
    scope.is_empty()
        || path == scope
        || path
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Resolve every document under `directory`.
///
/// Documents are found from the tree and from the workspace store, so a listing covers both
/// what has been stored and what has only just been written by something else. The store
/// lives at the *workspace root* even when `directory` is a subdirectory, so a scoped
/// listing still sees stored documents whose stub is absent. A document that will not
/// resolve is reported in [`Listing::unresolved`], never silently dropped; a store that
/// will not open is an error.
pub fn load_all(directory: &Path) -> Result<Listing, String> {
    let root = workspace_root(directory);
    let scope = scope_of(&root, directory);

    // One store open for the whole listing, not one per document (`Sources`).
    let sources = Sources::open(&root)?;
    let mut listing = Listing::default();
    for path in discover(directory) {
        match sources.load(&path) {
            Ok(document) => listing.documents.push(document),
            Err(error) => listing.unresolved.push((relative_of(&root, &path), error)),
        }
    }

    // Include stored documents whose stub is absent, so nothing stored is invisible.
    if let Some(store) = &sources.store {
        for summary in store.list().map_err(|error| error.to_string())? {
            let seen = listing
                .documents
                .iter()
                .any(|entry| entry.relative == summary.path)
                || listing
                    .unresolved
                    .iter()
                    .any(|(path, _)| *path == summary.path);
            if seen || !in_scope(&summary.path, &scope) {
                continue;
            }
            match store.document(&summary.path) {
                Ok(document) => listing.documents.push(Loaded {
                    path: root.join(&summary.path),
                    relative: summary.path,
                    document,
                }),
                Err(error) => listing.unresolved.push((summary.path, error.to_string())),
            }
        }
    }

    listing
        .documents
        .sort_by(|a, b| a.relative.cmp(&b.relative));
    listing.unresolved.sort();
    Ok(listing)
}

/// File extensions offered to search as source, beyond the `.dx` documents themselves.
///
/// An allow-list rather than "everything that decodes as UTF-8": a lock file, a minified
/// bundle, or a generated blob answers no question anyone asks, and indexing it only dilutes
/// the ranking of the files that do.
///
/// What belongs here is a language someone writes by hand. The list was once short enough to
/// be a bug: an Objective-C project's `.m` files and a Metal project's shaders were invisible,
/// so a question whose only answer was in them could not be reached by the cheap route at all —
/// on a first-contact repository that is the difference between landing and sending the caller
/// back to grep. When a project speaks a language not listed here, adding it is the fix.
const SEARCHABLE_SOURCE: &[&str] = &[
    // Systems and application languages.
    "rs", "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "m", "mm", "metal", "cu", "go", "zig", "swift",
    "java", "kt", "kts", "scala", "cs", "fs", "dart", "hs", "ml", "ex", "exs", "erl", "clj", "lua",
    "nim", "d", "pas", "asm", "s", // Scripting and the web.
    "js", "mjs", "cjs", "ts", "tsx", "jsx", "vue", "svelte", "py", "pyi", "rb", "php", "pl", "pm",
    "r", "jl", "sh", "bash", "zsh", "fish", "ps1",
    // Markup, style, data, and configuration a person writes.
    "md", "mdx", "rst", "adoc", "txt", "html", "htm", "css", "scss", "sass", "less", "sql",
    "graphql", "gql", "proto", "toml", "yaml", "yml", "json", "jsonc", "ini", "cfg", "conf", "env",
    "tf", "hcl", "cmake", "mk", "gradle", "bzl", "nix",
];

/// Extension-less filenames that are source all the same.
///
/// A C project's whole build is a `Makefile`, and a container's whole environment is a
/// `Dockerfile`; an extension-only allow-list cannot see either.
const SEARCHABLE_NAMES: &[&str] = &[
    "Makefile",
    "makefile",
    "GNUmakefile",
    "Dockerfile",
    "Containerfile",
    "Justfile",
    "justfile",
    "Rakefile",
    "Gemfile",
    "Procfile",
    "CMakeLists.txt",
];

/// Largest source file offered to the index.
///
/// Past this a file is a generated artifact or a data blob, not something a person wrote to be
/// read — and reading it costs the whole search its latency.
const MAX_SOURCE_BYTES: u64 = 512 * 1024;

/// Every source file under `directory`, read as a searchable document.
///
/// This is what makes "where is this decided?" answerable by the cheap route when the answer
/// lives in code rather than prose: a miss is what sends a session back to grepping and reading
/// whole files, which is the expensive route the index exists to replace. Unreadable files,
/// oversized ones, and anything the walker already refuses (build output, `node_modules`, the
/// store, hidden directories) are skipped in silence — a search must never fail because some
/// unrelated file in the tree is a binary.
///
/// Reading and chunking a file is per-file work with nothing shared, so it is spread across
/// the machine's cores ([`in_parallel`]). Output order is the sorted file order regardless of
/// how the work was split — a search that reordered itself by how busy the machine was would
/// not be a search anybody could test.
///
/// Complexity: `O(n)` in the bytes of the files offered, over the available cores.
fn source_corpus(directory: &Path) -> Vec<Loaded> {
    let mut files = git_listed_files(directory).unwrap_or_else(|| {
        let mut walked = Vec::new();
        collect_source_files(directory, &mut walked);
        walked
    });
    files.sort();
    let mut corpus: Vec<Loaded> = in_parallel(&files, |path| {
        let relative = path
            .strip_prefix(directory)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(path).ok()?;
        let document = doc_core::search::source_document(&relative, &text);
        (!document.blocks.is_empty()).then(|| Loaded {
            path: path.clone(),
            relative,
            document,
        })
    })
    .into_iter()
    .flatten()
    .collect();
    // A sparse worktree's tracked files that are not on disk: their text is in git.
    for (relative, text) in off_disk_sources(directory) {
        let document = doc_core::search::source_document(&relative, &text);
        if !document.blocks.is_empty() {
            corpus.push(Loaded {
                path: directory.join(&relative),
                relative,
                document,
            });
        }
    }
    corpus
}

/// The searchable files git would show in `directory` (tracked, and untracked but not ignored),
/// when it is a repository: a walk reads what `.gitignore` keeps out, and one ignored data
/// folder (3.2 GB of raw data) made every search there take 14 s.
fn git_listed_files(directory: &Path) -> Option<Vec<PathBuf>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let listed = String::from_utf8_lossy(&output.stdout);
    Some(
        listed
            .split('\0')
            .filter(|relative| !relative.is_empty() && searchable_path(relative))
            .map(|relative| directory.join(relative))
            .filter(|path| {
                fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_SOURCE_BYTES)
            })
            .collect(),
    )
}

/// Apply `work` to every item across the machine's cores, keeping the input's order.
///
/// The one concurrency primitive in this crate, and deliberately the plainest one: scoped
/// threads over contiguous slices, each writing its own `Vec`, joined in slice order. No
/// channel, no shared mutable state, no dependency — and no reordering, so a parallel run and
/// a serial one produce the same bytes. A single item, or a machine reporting one core, runs
/// on the calling thread rather than paying to start one.
fn in_parallel<T, R>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let chunk = items.len().div_ceil(cores.max(1)).max(1);
    if cores <= 1 || items.len() <= 1 {
        return items.iter().map(work).collect();
    }

    let work = &work;
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|slice| scope.spawn(move || slice.iter().map(work).collect::<Vec<R>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    })
}

/// Recursively collect source files, skipping what the document walker skips.
fn collect_source_files(directory: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            if !matches!(
                name,
                "node_modules" | "target" | "build" | "dist" | "__pycache__"
            ) {
                collect_source_files(&path, found);
            }
            continue;
        }
        let searchable = SEARCHABLE_NAMES.contains(&name)
            || path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| SEARCHABLE_SOURCE.contains(&extension));
        let sized = entry
            .metadata()
            .is_ok_and(|metadata| metadata.len() <= MAX_SOURCE_BYTES);
        if searchable && sized {
            found.push(path);
        }
    }
}

/// Tracked files this worktree does not have on disk because it is sparse (git's
/// skip-worktree bit), as workspace-relative paths.
///
/// A sparse worktree checks out only the files its owner changes, so a walk of the disk sees a
/// fraction of the repository and `dx_search` there cannot answer a question about the rest.
/// Git still holds every one of those files, in the index, so they are read from there. Empty
/// outside a git worktree, or when git cannot answer.
fn skip_worktree_paths(root: &Path) -> Vec<String> {
    let Ok(output) = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-v", "-z"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let entry = std::str::from_utf8(entry).ok()?;
            let relative = entry.strip_prefix("S ")?;
            (!relative.contains('\n')).then(|| relative.to_string())
        })
        .collect()
}

/// Whether the source walker would offer `relative` — the same rules as
/// [`collect_source_files`], applied to a path instead of a directory entry.
fn searchable_path(relative: &str) -> bool {
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.starts_with('.') {
            return false;
        }
        if parts.peek().is_some() {
            if matches!(
                part,
                "node_modules" | "target" | "build" | "dist" | "__pycache__"
            ) {
                return false;
            }
            continue;
        }
        return SEARCHABLE_NAMES.contains(&part)
            || Path::new(part)
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| SEARCHABLE_SOURCE.contains(&extension));
    }
    false
}

/// The text of each of `relatives` as the git index holds it, in one `git cat-file --batch`.
///
/// A path git cannot produce, a blob over [`MAX_SOURCE_BYTES`], and one that is not UTF-8 are
/// left out, as the disk walk leaves out the same files.
fn index_blobs(root: &Path, relatives: &[String]) -> Vec<(String, String)> {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    if relatives.is_empty() {
        return Vec::new();
    }
    let Ok(mut child) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Vec::new();
    };
    // Feed the requests from another thread: git answers as it reads, and a full pipe in
    // either direction would otherwise stall both sides.
    let requests: String = relatives
        .iter()
        .filter(|relative| !relative.contains('\n'))
        .map(|relative| format!(":./{relative}\n"))
        .collect();
    let asked: Vec<&String> = relatives
        .iter()
        .filter(|relative| !relative.contains('\n'))
        .collect();
    let mut found = Vec::new();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let _ = stdin.write_all(requests.as_bytes());
        });
        let mut reader = BufReader::new(stdout);
        for relative in asked {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                break;
            }
            // `<oid> blob <size>` — or `<spec> missing`, which carries no body.
            let mut fields = header.split_whitespace();
            let size = match (fields.next(), fields.next(), fields.next()) {
                (Some(_), Some("blob"), Some(size)) => size.parse::<usize>().ok(),
                _ => None,
            };
            let Some(size) = size else {
                continue;
            };
            let mut body = vec![0u8; size + 1];
            if reader.read_exact(&mut body).is_err() {
                break;
            }
            body.truncate(size);
            if (size as u64) <= MAX_SOURCE_BYTES {
                if let Ok(text) = String::from_utf8(body) {
                    found.push((relative.clone(), text));
                }
            }
        }
    });
    let _ = child.wait();
    found
}

/// Tracked source files absent from disk in a sparse worktree, with their text from the git
/// index, so a search in a sparse worktree reaches the whole repo.
#[must_use]
pub fn off_disk_sources(root: &Path) -> Vec<(String, String)> {
    let wanted: Vec<String> = skip_worktree_paths(root)
        .into_iter()
        .filter(|relative| searchable_path(relative) && !root.join(relative).exists())
        .collect();
    index_blobs(root, &wanted)
}

/// The text of the tracked file `relative` when this sparse worktree has not checked it out
/// (read-only: the file is not on disk), else `None`.
#[must_use]
pub fn not_checked_out_text(root: &Path, relative: &str) -> Option<String> {
    if relative.is_empty() || relative.ends_with(".dx") || root.join(relative).exists() {
        return None;
    }
    if !skip_worktree_paths(root)
        .iter()
        .any(|path| path == relative)
    {
        return None;
    }
    index_blobs(root, &[relative.to_string()])
        .into_iter()
        .next()
        .map(|(_, text)| text)
}

/// Whether the tracked source file `relative` is one this sparse worktree has not checked out.
#[must_use]
pub fn is_not_checked_out(root: &Path, relative: &str) -> bool {
    !relative.ends_with(".dx")
        && !root.join(relative).exists()
        && skip_worktree_paths(root)
            .iter()
            .any(|path| path == relative)
}

/// One search hit: a document, why it matched, and where the answer is.
#[derive(Debug, Clone)]
pub struct Hit {
    /// The matching document.
    pub document: Loaded,
    /// Relevance score from the index; higher is a better match.
    pub score: f64,
    /// Id of the block that best matches the query — the hit's answer, so a caller can
    /// hand its text over (or read its section) without a second search.
    pub block: Option<String>,
    /// The code the answer cites (see [`CodeMap`]); empty for a source file's hit.
    pub cites: Vec<Citation>,
}

/// Search a project for `query`, best matches first — its documents *and* its source files.
///
/// Documents and source rank in one index, which is why the store's own narrowed search is not
/// consulted here: two indexes would mean two scores with no honest way to order one against
/// the other, and the answer to "where is this decided?" is as often a `.rs` file as a
/// document. A miss is the expensive case — it sends the caller back to grepping and reading
/// whole files — so covering the tree matters more than narrowing it. Narrowing becomes the
/// store's to offer again once it indexes source too.
///
/// `limit` is the caller's whole budget — "Maximum hits", not one per corpus — so the result
/// never holds more than `limit` entries. Within that budget the ranking decides order; the
/// one thing it does not decide is whether a corpus is heard from at all, so a corpus holding
/// a real (above-[`drop_noise`]) answer is never shut out completely by the other — see
/// [`cap_without_shutout`] for how a seat is found for it without disturbing anyone's score
/// order.
///
/// Complexity: `O(n)` in the bytes of the project's documents and source files.
pub fn search(directory: &Path, query: &str, limit: usize) -> Result<Vec<Hit>, String> {
    let mut documents = load_all(directory)?.documents;
    // The source side is the tree as it stands (plus a sparse worktree's files from git).
    documents.extend(source_corpus(directory));
    // The project's own conversations and memory notes, and any folder it names in
    // `.doc/search-also` (one path a line): one query covers decisions, docs and code.
    documents.extend(crate::chat::corpus(directory));
    for also in also_roots(directory) {
        let mut more = load_all(&also)
            .map(|listing| listing.documents)
            .unwrap_or_default();
        more.extend(source_corpus(&also));
        more.extend(crate::chat::corpus(&also));
        for loaded in &mut more {
            loaded.relative = also.join(&loaded.relative).to_string_lossy().into_owned();
        }
        documents.extend(more);
    }
    let ranked = rank_by_block(&documents, query, limit);
    let mut hits = cap_without_shutout(drop_noise(ranked), limit);
    // The code an answer cites is found in the corpus this search already loaded: one map of
    // its files and definitions, built only when some hit can cite, and no further disk walk.
    if hits.iter().any(|hit| !is_source(&hit.document.relative)) {
        let map = CodeMap::of(&documents);
        for hit in hits.iter_mut().filter(|hit| !is_source(&hit.document.relative)) {
            let window = answer_window(hit, query);
            hit.cites = map.cite(&window);
        }
    }
    crate::coverage::record(directory, query, &hits);
    Ok(hits)
}

/// The text a hit's answer is read from for its citations: its answering block from the line
/// that answers the query, [`CITE_WINDOW`] bytes of it — the places named next to the answer,
/// not every place a long ledger ever named.
fn answer_window(hit: &Hit, query: &str) -> String {
    let Some(block) = hit
        .block
        .as_deref()
        .and_then(|id| hit.document.document.blocks.iter().find(|b| b.id == id))
    else {
        return String::new();
    };
    let mut text = block.text.clone();
    for item in &block.items {
        text.push('\n');
        text.push_str(&item_text(item));
    }
    let start = doc_core::search::answering_line(&text, query).unwrap_or(0);
    let window: String = text.lines().skip(start).collect::<Vec<_>>().join("\n");
    let mut end = CITE_WINDOW.min(window.len());
    while !window.is_char_boundary(end) {
        end -= 1;
    }
    window[..end].to_string()
}

/// Bytes of an answer read for the places it cites (see [`answer_window`]).
const CITE_WINDOW: usize = 1200;

/// Rank every searchable block as its own unit (its section's heading joins its title), and a
/// document by its best block: the block that states the answer competes with a whole file
/// that repeats the query's words, and a long session's one turn with a short report.
///
/// A long list is ranked item by item: a ledger of findings is one block holding dozens of
/// facts, and as one unit its length buries the one bullet that answers. The hit still names
/// the list's block, so a read of the hit is unchanged.
///
/// Each unit's score is then weighed by what kind of source it is ([`source_prior`]) and,
/// for code, by whether it defines what the question names
/// ([`doc_core::search::definition_boost`]); chat turns that only repeat a document found
/// alongside them are dropped ([`drop_echoes`]).
fn rank_by_block(documents: &[Loaded], query: &str, limit: usize) -> Vec<Hit> {
    const SEP: char = '\u{1}';
    let query_tokens = doc_core::search::distinct_tokens(query);
    let about_tests = doc_core::search::asks_about_tests(&query_tokens);
    let asks_for_code = asks_for_code(&query_tokens);
    let mut units: Vec<(String, Document)> = Vec::new();
    let mut weights: HashMap<String, f64> = HashMap::new();
    let mut defining: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut definitions: std::collections::HashSet<String> = std::collections::HashSet::new();
    for loaded in documents {
        let mut heading = String::new();
        for block in &loaded.document.blocks {
            if block.kind == "heading" {
                heading = block.text.clone();
                continue;
            }
            let is_definition = block.class_name == doc_core::search::DEFINITION_CLASS;
            if block.id.is_empty() {
                continue;
            }
            // A definition's own unit is labelled by what it defines and its comment, at the
            // title's weight: the name and the sentence saying what it is for are the words a
            // question about it uses.
            // A definition's own unit is labelled by its name and its comment's lead, at the
            // title's weight: the words a question about it uses.
            let label = if is_definition {
                format!("{} {}", block.label, lead_sentence(&block.alt))
            } else {
                String::new()
            };
            let title = format!("{} {heading} {label}", loaded.document.title);
            let mut weight = source_prior(&loaded.relative, block, about_tests);
            let raise = if asks_for_code {
                code_boost(&loaded.relative, block, &query_tokens)
            } else {
                1.0
            };
            weight *= raise;
            let pieces = if is_definition { vec![definition_head(block)] } else { unit_pieces(block) };
            for (part, piece) in pieces.into_iter().enumerate() {
                let key = format!("{}{SEP}{}{SEP}{part}", loaded.relative, block.id);
                weights.insert(key.clone(), weight);
                if raise > 1.0 {
                    defining.insert(key.clone());
                }
                if is_definition {
                    definitions.insert(key.clone());
                }
                let unit = Document {
                    title: title.clone(),
                    blocks: vec![piece],
                    ..Document::default()
                };
                units.push((key, unit));
            }
        }
    }
    let index = doc_core::search::SearchIndex::merge(in_parallel(&units, |(key, unit)| {
        doc_core::search::build_index([(key.as_str(), unit)])
    }));
    let by_path: HashMap<&str, &Loaded> = documents
        .iter()
        .map(|loaded| (loaded.relative.as_str(), loaded))
        .collect();
    let mut weighed: Vec<(String, f64)> = index
        .search(query)
        .into_iter()
        .map(|result| {
            let weight = weights.get(&result.path).copied().unwrap_or(1.0);
            (result.path, result.score * weight)
        })
        .collect();
    weighed.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(core::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    // A file may answer more than once, but never crowd the list: a document up to
    // [`PER_DOCUMENT`] of its blocks (a ledger's finding and the loop that measured it), a
    // source file one, plus the chunk defining what the question names when that is not its
    // best (a header and the function it describes); each further block scoring at least
    // [`PER_FILE_SHARE`] of the file's best.
    let mut best_of: HashMap<String, (f64, usize)> = HashMap::new();
    let mut shown_ranges: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut blocks_seen = std::collections::HashSet::new();
    let mut taken = [0usize; 2];
    let hits: Vec<Hit> = weighed
        .into_iter()
        .filter_map(|(key, score)| {
            let mut fields = key.split(SEP);
            let (path, block) = (fields.next()?, fields.next()?);
            let corpus = usize::from(!path.ends_with(".dx"));
            if !blocks_seen.insert((path.to_string(), block.to_string())) || taken[corpus] >= limit * 2 {
                return None;
            }
            let entry = best_of.entry(path.to_string()).or_insert((score, 0));
            let defines = defining.contains(&key) || definitions.contains(&key);
            let room = if corpus == 0 { PER_DOCUMENT } else { 1 + usize::from(defines) };
            if entry.1 >= room || (entry.1 > 0 && score < PER_FILE_SHARE * entry.0) {
                return None;
            }
            // Lines already shown are not shown again: a definition and the window around it
            // are one answer.
            let range = line_range(block);
            let shown = shown_ranges.entry(path.to_string()).or_default();
            if range.is_some_and(|(a, b)| shown.iter().any(|(c, d)| a <= *d && *c <= b)) {
                return None;
            }
            if let Some(range) = range {
                shown.push(range);
            }
            entry.1 += 1;
            taken[corpus] += 1;
            by_path.get(path).map(|loaded| Hit {
                block: Some(block.to_string()),
                cites: Vec::new(),
                document: (*loaded).clone(),
                score,
            })
        })
        .collect();
    drop_echoes(hits)
}

/// A definition's unit as ranked: its comment, its signature and the first
/// [`DEFINITION_HEAD_LINES`] lines of its body. What a thing is for is stated there; the rest
/// of a long body is detail its window chunk already ranks, and would only dilute the unit.
fn definition_head(block: &doc_core::model::Block) -> doc_core::model::Block {
    let signature = block
        .text
        .lines()
        .position(|line| line.contains(block.label.as_str()))
        .unwrap_or(0);
    let text = block
        .text
        .lines()
        .take(signature + 1 + DEFINITION_HEAD_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    doc_core::model::Block { text, ..block.clone() }
}

/// Body lines a definition's ranked unit keeps after its signature (see [`definition_head`]).
const DEFINITION_HEAD_LINES: usize = 4;

/// A comment's first sentence, at most [`LEAD_CHARS`] bytes: what the thing is for, without
/// the history and caveats that follow and would dilute a label.
fn lead_sentence(comment: &str) -> &str {
    let end = comment.find(". ").unwrap_or(comment.len()).min(LEAD_CHARS);
    let mut end = end.min(comment.len());
    while !comment.is_char_boundary(end) {
        end -= 1;
    }
    &comment[..end]
}

/// Longest comment lead [`lead_sentence`] keeps.
const LEAD_CHARS: usize = 160;

/// The 1-based line range a source block's id names (`L12-L40`), when it names one.
fn line_range(block: &str) -> Option<(usize, usize)> {
    let (first, last) = block.strip_prefix('L')?.split_once("-L")?;
    Some((first.parse().ok()?, last.parse().ok()?))
}

/// Most blocks one document may hold among a search's hits (see [`rank_by_block`]).
const PER_DOCUMENT: usize = 2;
/// Share of a file's best block score a further block of it must reach to be listed too.
const PER_FILE_SHARE: f64 = 0.5;

/// The pieces a block is ranked as: the block whole, and a list of more than [`LIST_SPLIT`]
/// items also one piece an item (its nested items with it). A list scores as its best
/// piece, so a ledger is found by the one finding that answers and a rule list by all of
/// its rules together.
fn unit_pieces(block: &doc_core::model::Block) -> Vec<doc_core::model::Block> {
    let is_list = matches!(block.kind.as_str(), "bulleted-list" | "numbered-list" | "checklist");
    let mut pieces = vec![block.clone()];
    if is_list && block.items.len() > LIST_SPLIT {
        // Only what ranking reads is carried: the kind and id, and the one item. Cloning the
        // whole block for each item copied the list once per item, N² for a list of N.
        pieces.extend(block.items.iter().map(|item| doc_core::model::Block {
            kind: block.kind.clone(),
            id: block.id.clone(),
            items: vec![item.clone()],
            ..doc_core::model::Block::default()
        }));
    }
    pieces
}

/// Items a list may hold and still be ranked whole (see [`unit_pieces`]).
const LIST_SPLIT: usize = 3;

/// What kind of source a block comes from, as a weight on its score.
///
/// A project's documents state its findings and rulings; its code states what it does;
/// both answer at full weight. The rest repeat or surround them, and lose to them when the
/// words match equally:
/// - a **conversation turn** is where a fact was first said, so the owner's own words
///   ([`PRIOR_SPOKEN`]) rank above the assistant's account of them ([`PRIOR_ACCOUNT`]), and
///   a delegated agent's transcript, which mostly restates the brief it was given, lowest
///   ([`PRIOR_DELEGATED`]);
/// - **recipes, scripts and data** ([`PRIOR_SCRIPT`]) name things to run, not why;
/// - **tests** ([`PRIOR_TEST`]) repeat a fact to check it, unless the question is about
///   tests.
fn source_prior(relative: &str, block: &doc_core::model::Block, about_tests: bool) -> f64 {
    let lower = relative.to_ascii_lowercase();
    if lower.ends_with(".jsonl") {
        if lower.contains("/subagents/") {
            return PRIOR_DELEGATED;
        }
        return if block.text.starts_with("user ") {
            PRIOR_SPOKEN
        } else {
            PRIOR_ACCOUNT
        };
    }
    if lower.ends_with(".dx") || lower.ends_with(".md") {
        return 1.0;
    }
    if !about_tests && (is_test_path(&lower) || doc_core::search::is_test_code(&block.text)) {
        return PRIOR_TEST;
    }
    let extension = lower.rsplit('.').next().unwrap_or("");
    if SCRIPT_EXTENSIONS.contains(&extension) {
        return PRIOR_SCRIPT;
    }
    1.0
}

/// The weights of [`source_prior`].
const PRIOR_SPOKEN: f64 = 0.9;
const PRIOR_ACCOUNT: f64 = 0.7;
const PRIOR_DELEGATED: f64 = 0.45;
const PRIOR_SCRIPT: f64 = 0.8;
const PRIOR_TEST: f64 = 0.4;

/// Extensions of files that are run or read as data rather than read as the program.
const SCRIPT_EXTENSIONS: &[&str] = &[
    "ps1", "sh", "bash", "zsh", "bat", "cmd", "json", "jsonc", "yaml", "yml", "toml", "tsv",
    "csv", "txt", "log", "ini", "cfg", "conf", "env",
];

/// Whether a path names a test file or test folder (`soup_test.c`, `tests/`, `foo.spec.ts`).
fn is_test_path(lower: &str) -> bool {
    let name = lower.rsplit('/').next().unwrap_or(lower);
    lower.contains("/tests/")
        || lower.contains("/test/")
        || name.starts_with("test_")
        || name.contains("_test")
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// Whether the question asks for a piece of code by its kind ("which function", "what
/// method", "where is it defined"): only then is the chunk that defines a named thing the
/// answer, rather than the prose that explains it.
fn asks_for_code(query_tokens: &[String]) -> bool {
    let intent = doc_core::search::distinct_tokens(CODE_INTENT);
    query_tokens.iter().any(|token| intent.contains(token))
}

/// Words that ask for code by its kind (see [`asks_for_code`]).
const CODE_INTENT: &str =
    "function method routine procedure implementation implemented defined definition class struct constant computed decides handled";

/// A code block's raise for defining what the query names; `1.0` for anything that is not
/// source code.
fn code_boost(relative: &str, block: &doc_core::model::Block, query_tokens: &[String]) -> f64 {
    let lower = relative.to_ascii_lowercase();
    if lower.ends_with(".dx") || lower.ends_with(".md") || lower.ends_with(".jsonl") {
        return 1.0;
    }
    doc_core::search::definition_boost(&block.text, query_tokens)
}

/// Drop each conversation turn that only repeats a document hit: one that shares a run of
/// [`ECHO_WORDS`] words with the answering block of a document ranked anywhere in `hits`.
/// The document is where the fact is kept and corrected; its echo in a transcript is the same
/// answer again, costing a seat.
fn drop_echoes(hits: Vec<Hit>) -> Vec<Hit> {
    let answer_words = |hit: &Hit| -> Vec<String> {
        let text = hit
            .block
            .as_deref()
            .and_then(|id| hit.document.document.blocks.iter().find(|b| b.id == id))
            .map(|block| {
                let mut text = block.text.clone();
                for item in &block.items {
                    text.push(' ');
                    text.push_str(&item_text(item));
                }
                text
            })
            .unwrap_or_default();
        text.split_whitespace().map(str::to_lowercase).collect()
    };
    let mut kept_runs: std::collections::HashSet<Vec<String>> = std::collections::HashSet::new();
    for hit in hits.iter().filter(|hit| !hit.document.relative.ends_with(".jsonl")) {
        for run in answer_words(hit).windows(ECHO_WORDS) {
            kept_runs.insert(run.to_vec());
        }
    }
    hits.into_iter()
        .filter(|hit| {
            !hit.document.relative.ends_with(".jsonl")
                || !answer_words(hit)
                    .windows(ECHO_WORDS)
                    .any(|run| kept_runs.contains(run))
        })
        .collect()
}

/// An item's text with its nested items', for comparing whole answers.
fn item_text(item: &doc_core::model::Item) -> String {
    let mut text = item.text.clone();
    for nested in &item.nested {
        text.push(' ');
        text.push_str(&item_text(nested));
    }
    text
}

/// Words in a row a turn must share with a document to count as repeating it.
const ECHO_WORDS: usize = 12;

/// One place a block's text cites in the project's code, resolved: `fab_energy.c:94` or
/// `src/store.rs:120-140` becomes the file found under the search's folders and the lines
/// around the cited ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Citation {
    /// Path of the cited file, as found (relative to the folder searched, or absolute for a
    /// folder `.doc/search-also` names).
    pub path: String,
    /// First and last line shown, 1-based and inclusive.
    pub lines: (usize, usize),
    /// Those lines' text.
    pub text: String,
}

/// The project's code as one search loaded it: every source file by name, and every
/// definition by the name it defines — what a document's citations resolve against.
///
/// Built from the corpus in hand, so resolving a citation costs a lookup, never a walk.
/// Citations used to walk every search folder for each place each hit named, and read every
/// file of every folder for each name; a search whose hits named a few dozen places took
/// minutes.
pub struct CodeMap<'a> {
    /// Source files by file name (`fab_energy.c`), in corpus order: the folder searched first,
    /// then its search-also folders.
    files: HashMap<&'a str, Vec<&'a Loaded>>,
    /// Definitions by the name they define: the file, and its first and last line.
    definitions: HashMap<&'a str, (&'a Loaded, usize, usize)>,
}

impl<'a> CodeMap<'a> {
    /// The map of `corpus`'s source files and their definitions.
    #[must_use]
    pub fn of(corpus: &'a [Loaded]) -> Self {
        let mut files: HashMap<&str, Vec<&Loaded>> = HashMap::new();
        let mut definitions = HashMap::new();
        for loaded in corpus.iter().filter(|loaded| is_source(&loaded.relative)) {
            let name = loaded.relative.rsplit('/').next().unwrap_or(&loaded.relative);
            files.entry(name).or_default().push(loaded);
            for block in &loaded.document.blocks {
                if block.class_name != doc_core::search::DEFINITION_CLASS {
                    continue;
                }
                if let Some((first, last)) = line_range(&block.id) {
                    definitions.entry(block.label.as_str()).or_insert((loaded, first, last));
                }
            }
        }
        CodeMap { files, definitions }
    }

    /// The code `text` cites: each `file.ext:line` or `file.ext:first-last` place whose file
    /// is in the map (the first whose path ends with the one cited), with [`CITE_CONTEXT`]
    /// lines either side; then each code name it cites without a place (`bid_bits`,
    /// `market_tickets()`), from its definition's first line. At most [`CITES_PER_HIT`], in
    /// the order cited; a place or a name the map does not hold is left out.
    #[must_use]
    pub fn cite(&self, text: &str) -> Vec<Citation> {
        let mut found: Vec<Citation> = Vec::new();
        for (cited, first, last) in cited_places(text) {
            if found.len() >= CITES_PER_HIT {
                return found;
            }
            let name = cited.rsplit('/').next().unwrap_or(&cited);
            let Some(loaded) = self.files.get(name).and_then(|candidates| {
                candidates
                    .iter()
                    .find(|loaded| loaded.relative.ends_with(cited.as_str()))
            }) else {
                continue;
            };
            let lines = file_lines(loaded);
            if first == 0 || first > lines.len() {
                continue;
            }
            let from = first.saturating_sub(CITE_CONTEXT).max(1);
            let to = (last + CITE_CONTEXT).min(lines.len());
            push_citation(&mut found, loaded, &lines, from, to);
        }
        for name in cited_names(text) {
            if found.len() >= CITES_PER_HIT {
                break;
            }
            if found.iter().any(|citation| citation.text.contains(name.as_str())) {
                continue;
            }
            let Some((loaded, first, last)) = self.definitions.get(name.as_str()) else {
                continue;
            };
            let lines = file_lines(loaded);
            let to = (*last).min(first + NAMED_LINES - 1).min(lines.len());
            if *first == 0 || *first > to {
                continue;
            }
            push_citation(&mut found, loaded, &lines, *first, to);
        }
        found
    }
}

/// A hit's citations as the wire carries them (`dx_search`, `dx search --json`): the path,
/// the line range (`7-13`) and the lines' text of each.
#[must_use]
pub fn cites_json(cites: &[Citation]) -> serde_json::Value {
    serde_json::Value::Array(
        cites
            .iter()
            .map(|c| {
                serde_json::json!({
                    "path": c.path,
                    "lines": format!("{}-{}", c.lines.0, c.lines.1),
                    "text": c.text,
                })
            })
            .collect(),
    )
}

/// Add the citation of `loaded`'s lines `from..=to` (1-based) to `found`, unless it is there
/// already.
fn push_citation(found: &mut Vec<Citation>, loaded: &Loaded, lines: &[String], from: usize, to: usize) {
    let citation = Citation {
        path: loaded.relative.clone(),
        lines: (from, to),
        text: lines[from - 1..to].join("\n"),
    };
    if !found.contains(&citation) {
        found.push(citation);
    }
}

/// A source file's lines: from disk — it was listed at no more than [`MAX_SOURCE_BYTES`] —
/// or, for a sparse worktree's file whose text came from git, rebuilt from its chunks.
fn file_lines(loaded: &Loaded) -> Vec<String> {
    if let Ok(text) = fs::read_to_string(&loaded.path) {
        return text.lines().map(str::to_string).collect();
    }
    let mut lines: Vec<String> = Vec::new();
    for block in &loaded.document.blocks {
        if block.class_name == doc_core::search::DEFINITION_CLASS {
            continue;
        }
        let Some((first, _)) = line_range(&block.id) else {
            continue;
        };
        for (offset, line) in block.text.lines().enumerate() {
            let at = first - 1 + offset;
            if lines.len() <= at {
                lines.resize(at + 1, String::new());
            }
            lines[at] = line.to_string();
        }
    }
    lines
}

/// Lines shown either side of a cited line (see [`CodeMap::cite`]).
const CITE_CONTEXT: usize = 3;
/// Most citations one hit carries (see [`CodeMap::cite`]).
const CITES_PER_HIT: usize = 3;
/// Lines a citation by name shows from its definition's first line (its comment included).
const NAMED_LINES: usize = 16;

/// The code names `text` cites without a place: a word written as code (in backticks, or
/// followed by `()`) that reads as an identifier — holding `_` or a case change, at least
/// [`MIN_NAME`] characters — in order, once each.
fn cited_names(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut at = 0;
    while at < bytes.len() {
        if !(bytes[at].is_alphabetic() || bytes[at] == '_') || (at > 0 && (bytes[at - 1].is_alphanumeric() || bytes[at - 1] == '_' || bytes[at - 1] == '.' || bytes[at - 1] == '/')) {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && (bytes[at].is_alphanumeric() || bytes[at] == '_') {
            at += 1;
        }
        let word: String = bytes[start..at].iter().collect();
        let in_backticks = start > 0 && bytes[start - 1] == '`';
        let called = bytes.get(at) == Some(&'(');
        let compound = word.contains('_') || word.chars().zip(word.chars().skip(1)).any(|(a, b)| a.is_lowercase() && b.is_uppercase());
        if (in_backticks || called) && compound && word.len() >= MIN_NAME && !names.contains(&word) {
            names.push(word);
        }
    }
    names
}

/// Shortest name [`cited_names`] reads as a code name.
const MIN_NAME: usize = 4;

/// Whether a search hit's path is a source file rather than a document, a note or a
/// conversation: a source file cites nothing worth resolving, it *is* the code.
#[must_use]
pub fn is_source(relative: &str) -> bool {
    let lower = relative.to_ascii_lowercase();
    !(lower.ends_with(".dx") || lower.ends_with(".md") || lower.ends_with(".jsonl"))
}

/// The `file.ext:line` and `file.ext:first-last` places named in `text`, in order.
fn cited_places(text: &str) -> Vec<(String, usize, usize)> {
    let mut places = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || matches!(c, '`' | '(' | ')' | ',' | ';' | '"' | '\'')) {
        let Some((file, place)) = word.rsplit_once(':') else { continue };
        let place = place.trim_end_matches(|c: char| !c.is_ascii_digit());
        let (first, last) = match place.split_once('-') {
            Some((a, b)) => (a.parse().ok(), b.parse().ok()),
            None => (place.parse().ok(), place.parse().ok()),
        };
        let (Some(first), Some(last)) = (first, last) else { continue };
        let has_extension = file
            .rsplit('/')
            .next()
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(stem, ext)| !stem.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()) && !ext.is_empty());
        if has_extension && last >= first {
            places.push((file.to_string(), first, last));
        }
    }
    places
}

/// The folders `directory/.doc/search-also` names, one a line (`~/` is the home folder), that
/// exist and are not `directory` itself.
fn also_roots(directory: &Path) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    fs::read_to_string(directory.join(".doc").join("search-also"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            line.strip_prefix("~/")
                .map_or_else(|| PathBuf::from(line), |rest| home.join(rest))
        })
        .filter(|path| {
            path.is_dir() && fs::canonicalize(path).ok() != fs::canonicalize(directory).ok()
        })
        .collect()
}

/// Truncate `ranked` (already best-score-first) to `limit` hits, without letting that cut
/// erase one corpus entirely when it holds a surviving, above-noise answer.
///
/// The naive top slice is score-honest but can still repeat the bug this replaced: a corpus
/// with only mediocre hits can still hold every one of the first `limit` seats when the other
/// corpus's one real answer sits at position `limit + 1` — a long file that mentions the query
/// everywhere used to crowd out the document that explains it, and a question only the code
/// answers had no seat left by the time documents were done filling the list. So: take the top
/// slice, and if it wholly excludes a corpus that has a real hit waiting just past the cut,
/// that hit takes the weakest seat held by a corpus that is not down to its own last one —
/// never the sole seat of the *other* minority corpus, or the trade would just relocate the
/// shutout instead of fixing it.
fn cap_without_shutout(ranked: Vec<Hit>, limit: usize) -> Vec<Hit> {
    if limit == 0 || ranked.len() <= limit {
        return ranked;
    }
    let is_document = |hit: &Hit| hit.document.relative.ends_with(".dx");
    let mut kept: Vec<Hit> = ranked[..limit].to_vec();
    let rest = &ranked[limit..];

    for wanted in [true, false] {
        if kept.iter().any(|hit| is_document(hit) == wanted) {
            continue;
        }
        let Some(rescue) = rest.iter().find(|hit| is_document(hit) == wanted) else {
            continue;
        };
        let victim = kept.iter().rposition(|hit| {
            is_document(hit) != wanted
                && kept
                    .iter()
                    .filter(|other| is_document(other) == is_document(hit))
                    .count()
                    > 1
        });
        if let Some(position) = victim {
            kept[position] = rescue.clone();
        }
    }

    kept.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(core::cmp::Ordering::Equal)
            .then_with(|| a.document.relative.cmp(&b.document.relative))
    });
    kept
}

/// Share of the best hit's score a hit must reach to be worth a caller's attention.
///
/// The engine returns everything that matched at all, which is right for a ranking and wrong
/// for an answer: a hit two orders of magnitude below the best one matched an incidental word,
/// and printing it costs the caller a paragraph to conclude what the score already said. This
/// was visible the moment `dx index` scaffolded a project — a placeholder line reading "TODO:
/// what docs/ is for" came back against every question, because a fresh index has few documents
/// and something in them always matches faintly.
const NOISE_FLOOR: f64 = 0.10;

/// Drop hits so far below the best one that they answer nothing.
///
/// Deliberately conservative: the cut is relative to the best hit, so a query where everything
/// scores low keeps its whole ranking, and a single strong answer is never trimmed away by the
/// weak ones around it. Ordering is untouched.
fn drop_noise(ranked: Vec<Hit>) -> Vec<Hit> {
    let Some(best) = ranked
        .iter()
        .map(|hit| hit.score)
        .fold(None::<f64>, |best, score| {
            Some(best.map_or(score, |b| b.max(score)))
        })
    else {
        return ranked;
    };
    let floor = best * NOISE_FLOOR;
    ranked
        .into_iter()
        .filter(|hit| hit.score >= floor)
        .collect()
}

#[cfg(test)]
mod tests {
    /// A source file of `text` at `relative` under `root`, loaded as search loads it.
    fn source_at(root: &Path, relative: &str, text: &str) -> Loaded {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(&path, text).expect("write");
        Loaded {
            path,
            relative: relative.to_string(),
            document: doc_core::search::source_document(relative, text),
        }
    }

    #[test]
    fn a_finding_brings_the_lines_it_cites_and_the_functions_it_names() {
        let root = std::env::temp_dir().join(format!("dx-cites-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let body: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let corpus = vec![
            source_at(&root, "src/market.c", &body),
            source_at(
                &root,
                "src/rent.c",
                "int a;\n/* whether a bid keeps its room */\nstatic int energy_keeps(double b) {\n    return b > 0;\n}\n",
            ),
        ];
        let map = CodeMap::of(&corpus);
        let cites = map.cite("the arrival bids everything (market.c:10, see `src/market.c:12-13`; gone.c:4)");
        assert_eq!(cites.len(), 2, "{cites:?}");
        assert_eq!((cites[0].path.as_str(), cites[0].lines), ("src/market.c", (7, 13)));
        assert!(cites[0].text.contains("line 10"));
        assert_eq!(cites[1].lines, (9, 16));
        let named = map.cite("rent is kept by `energy_keeps`, see bid_bits() too");
        assert_eq!(named.len(), 1, "{named:?}");
        assert_eq!((named[0].path.as_str(), named[0].lines), ("src/rent.c", (2, 5)));
        let _ = fs::remove_dir_all(&root);
    }

    /// The regression this replaced: resolving walked every search folder for each place a
    /// hit named, and a hit naming many places took minutes. Now a place the corpus does not
    /// hold costs a map lookup, whatever the disk around it holds.
    #[test]
    fn a_hit_naming_many_unknown_places_resolves_at_once() {
        let corpus = vec![Loaded {
            path: PathBuf::from("/nowhere/a.c"),
            relative: "a.c".to_string(),
            document: doc_core::search::source_document("a.c", "int a;\n"),
        }];
        let map = CodeMap::of(&corpus);
        let text: String = (0..5000).map(|n| format!("gone{n}.c:{n} `missing_{n}` ")).collect();
        let started = std::time::Instant::now();
        assert!(map.cite(&text).is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[test]
    fn a_sparse_files_cited_lines_are_rebuilt_from_its_chunks() {
        let text = "one\ntwo\nthree\n\nfive\nsix\n";
        let loaded = Loaded {
            path: PathBuf::from("/not/on/disk/x.rs"),
            relative: "x.rs".to_string(),
            document: doc_core::search::source_document("x.rs", text),
        };
        let lines = file_lines(&loaded);
        assert_eq!(lines[..6], ["one", "two", "three", "", "five", "six"]);
    }

    #[test]
    fn a_long_list_is_found_by_its_one_answering_item_and_whole() {
        let block = doc_core::model::Block {
            kind: "bulleted-list".into(),
            id: "findings".into(),
            items: (0..5)
                .map(|n| doc_core::model::Item { text: format!("finding {n}"), ..Default::default() })
                .collect(),
            ..Default::default()
        };
        let pieces = unit_pieces(&block);
        assert_eq!(pieces.len(), 6);
        assert_eq!(pieces[0].items.len(), 5);
        assert!(pieces[1..].iter().all(|piece| piece.items.len() == 1 && piece.id == "findings"));
    }

    #[test]
    fn transcripts_tests_and_scripts_weigh_less_than_documents_and_code() {
        let block = doc_core::model::Block { text: "user 2026 the rule".into(), ..Default::default() };
        let code = doc_core::model::Block { text: "fn settle() {}".into(), ..Default::default() };
        assert!((source_prior("notes/decisions.dx", &block, false) - 1.0).abs() < f64::EPSILON);
        assert!(source_prior("chat/a.jsonl", &block, false) > source_prior("chat/subagents/b.jsonl", &block, false));
        assert!(source_prior("src/soup_test.c", &code, false) < 1.0);
        assert!((source_prior("src/soup_test.c", &code, true) - 1.0).abs() < f64::EPSILON);
        assert!(source_prior("run-v242.ps1", &code, false) < source_prior("src/market.rs", &code, false));
    }

    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dx-resolver-tests-{label}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch root");
        // Mark it a workspace so root detection does not climb into the real repository.
        fs::create_dir_all(root.join(".doc")).expect("marker");
        fs::canonicalize(&root).expect("canonical root")
    }

    const NOTES: &str = "::heading level=1 id=notes\nNotes\n::end\n\n::paragraph id=p\nkubernetes scheduling notes\n::end\n";

    #[test]
    fn a_missing_file_is_told_apart_from_an_unresolvable_pointer() {
        // Two failures that look alike from the outside and want opposite advice: one
        // wants `dx new`, the other wants `dx sync`. A message that says neither costs
        // the reader the whole diagnosis.
        let root = scratch("missing");
        let missing = read(&root.join("nothing-here.dx")).expect_err("no file");
        assert!(missing.contains("dx new"), "{missing}");
        assert!(!missing.contains("dx sync"), "{missing}");

        fs::write(
            root.join("orphan.dx"),
            format!("~ dx1 {}\n", "0".repeat(64)),
        )
        .expect("pointer");
        let orphan = read(&root.join("orphan.dx")).expect_err("nothing behind it");
        assert!(orphan.contains("dx sync"), "{orphan}");
    }

    #[test]
    fn parallel_work_comes_back_in_the_order_it_went_in() {
        // The whole safety of the parallel corpus build: a search that reordered itself by
        // how busy the machine was would not be a search anybody could test.
        let items: Vec<usize> = (0..1000).collect();
        assert_eq!(
            in_parallel(&items, |n| n * 2),
            items.iter().map(|n| n * 2).collect::<Vec<_>>()
        );
        assert_eq!(in_parallel(&items[..1], |n| *n), vec![0]);
        assert!(in_parallel::<usize, usize>(&[], |n| *n).is_empty());
    }

    #[test]
    fn a_listing_and_a_single_read_resolve_a_pointer_the_same_way() {
        // `Sources` exists to open the store once for a listing; the one thing it must not
        // do is answer differently from the single-document path.
        let root = scratch("one-answer");
        save(&root.join("notes.dx"), &parse(NOTES)).expect("save");
        assert!(stub::is_stub(
            &fs::read_to_string(root.join("notes.dx")).expect("pointer")
        ));

        let listed = load_all(&root).expect("listing");
        assert_eq!(listed.documents.len(), 1);
        assert_eq!(
            listed.documents[0].document,
            parse(&read(&root.join("notes.dx")).expect("read"))
        );
    }

    #[test]
    fn a_folder_read_walks_sorted_and_skips_hidden_entries_and_build_caches() {
        let root = scratch("folder-read");
        fs::create_dir_all(root.join("src/deep")).expect("dirs");
        fs::create_dir_all(root.join("src/target")).expect("dirs");
        fs::create_dir_all(root.join("src/node_modules")).expect("dirs");
        fs::write(root.join("src/b.rs"), "b").expect("write");
        fs::write(root.join("src/a.rs"), "a").expect("write");
        fs::write(root.join("src/deep/c.rs"), "c").expect("write");
        fs::write(root.join("src/.hidden"), "no").expect("write");
        fs::write(root.join("src/target/junk"), "no").expect("write");
        fs::write(root.join("src/node_modules/junk"), "no").expect("write");

        let resolver = FolderResolver {
            folder: root.clone(),
        };
        let files = resolver.files_under("src").expect("a real folder answers");
        let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["src/a.rs", "src/b.rs", "src/deep/c.rs"]);
        assert!(
            resolver.files_under("src/a.rs").is_none(),
            "a file is not a folder"
        );
        assert!(resolver.files_under("gone").is_none());
    }

    /// A gate beside its sources reads `.`: the files come
    /// back as they are named beside the document, and the documents there are left out, or
    /// the gate's own document, rewritten by every run it folds, would stale it forever.
    #[test]
    fn a_read_of_the_document_s_own_folder_names_its_sources_and_leaves_documents_out() {
        let root = scratch("own-folder-read");
        fs::create_dir_all(root.join("build")).expect("dirs");
        fs::write(root.join("build.sh"), "cc").expect("write");
        fs::write(root.join("build/out"), "o").expect("write");
        fs::write(root.join("gates.dx"), NOTES).expect("write");
        let resolver = FolderResolver {
            folder: root.clone(),
        };
        let files = resolver.files_under(".").expect("the own folder answers");
        let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["build.sh", "build/out"]);
        assert_eq!(doc_core::resolve::confined_with_parent_refs("."), Some("."));
        assert_eq!(doc_core::resolve::confined_with_parent_refs("a/./b"), None);
    }

    #[test]
    fn two_different_binaries_never_share_a_fingerprint_contribution() {
        // Lossy conversion collapses invalid-UTF-8 runs to identical replacement
        // characters, which once let a rebuilt wasm engine slip past a `reads=` gate.
        // A binary contributes its bytes' digest, so any byte change is a change.
        let root = scratch("binary-read");
        fs::create_dir_all(root.join("built")).expect("dirs");
        let resolver = FolderResolver {
            folder: root.clone(),
        };
        fs::write(root.join("built/engine.wasm"), [0xFF, 0xFE]).expect("write");
        let first = resolver.files_under("built").expect("folder");
        fs::write(root.join("built/engine.wasm"), [0xFE, 0xFF]).expect("write");
        let second = resolver.files_under("built").expect("folder");
        assert_ne!(first, second, "a changed binary must change the read");
        assert!(
            String::from_utf8_lossy(&[0xFF, 0xFE]) == String::from_utf8_lossy(&[0xFE, 0xFF]),
            "the lossy views really do collide — that is the trap this pins"
        );
    }

    #[test]
    fn resolver_file_resolves_dx_pointers_to_their_true_content() {
        // A .dx file is a one-line pointer on disk; FolderResolver::file() must hand back
        // the resolved document, never the pointer bytes. This is especially critical for
        // blocks declaring reads=some.dx, which use FolderResolver to fingerprint their
        // inputs — fingerprinting pointer bytes instead of content means changing a document
        // through the store (its true home) while the pointer stub stays syntactically
        // identical would not stale the block's verdict, violating the foundational rule
        // that "the resolver always hands back the true document."
        let root = scratch("resolver-pointer-resolution");

        // Create and store a document through save(), so it becomes a pointer on disk.
        let source_path = root.join("data.dx");
        let initial_content = "::paragraph id=p\nfirst version\n::end\n";
        save(&source_path, &parse(initial_content)).expect("save source");

        // Verify it is a pointer on disk.
        let raw_pointer = fs::read_to_string(&source_path).expect("read pointer");
        assert!(
            stub::is_stub(&raw_pointer),
            "save() must create a pointer, got {raw_pointer:?}"
        );
        assert!(
            !raw_pointer.contains("first version"),
            "pointer must not contain content"
        );

        // Create a resolver in the root directory and read the pointer through it.
        let resolver = FolderResolver {
            folder: root.clone(),
        };
        let resolved = resolver
            .file("data.dx")
            .expect("resolver must hand back the content");
        assert_eq!(
            resolved, initial_content,
            "FolderResolver::file() must resolve .dx pointers to their true content"
        );
        assert!(
            !resolved.starts_with("~ dx1 "),
            "resolved content must not be a pointer"
        );

        // Now update the document through the store while leaving the pointer on disk.
        let updated_content = "::paragraph id=p\nsecond version\n::end\n";
        save(&source_path, &parse(updated_content)).expect("save update");

        // Resolve through the resolver again — it must now hand back the updated content.
        let resolved_updated = resolver
            .file("data.dx")
            .expect("resolver must hand back the updated content");
        assert_eq!(
            resolved_updated, updated_content,
            "FolderResolver::file() must reflect updated content from the store"
        );
        assert_ne!(
            resolved, resolved_updated,
            "changing stored content must change what the resolver hands back"
        );
    }

    #[test]
    fn a_saved_document_is_a_pointer_on_disk_and_real_content_through_the_resolver() {
        let root = scratch("pointer");
        let path = root.join("notes.dx");
        save(&path, &parse(NOTES)).expect("save");

        let raw = fs::read_to_string(&path).expect("read raw");
        assert!(stub::is_stub(&raw), "expected a pointer, found {raw:?}");
        assert!(!raw.contains("kubernetes"));

        assert_eq!(read(&path).expect("resolve"), NOTES);
        assert_eq!(load(&path).expect("load").title(), "Notes");
    }

    #[test]
    fn plain_text_written_by_anything_else_is_returned_as_the_newest_truth() {
        let root = scratch("external-edit");
        let path = root.join("outside.dx");
        fs::write(&path, NOTES).expect("external write");
        assert_eq!(read(&path).expect("resolve"), NOTES);
    }

    #[test]
    fn a_pointer_resolves_from_the_packs_with_no_database_present() {
        // The fresh-clone case: stubs and repo.dxcp committed, index.db absent.
        let root = scratch("fresh-clone");
        let path = root.join("notes.dx");
        save(&path, &parse(NOTES)).expect("save");
        fs::remove_file(root.join(".doc/index.db")).expect("drop index");

        assert!(stub::is_stub(
            &fs::read_to_string(&path).expect("stub still there")
        ));
        assert_eq!(read(&path).expect("resolve from pack"), NOTES);
    }

    #[test]
    fn a_run_result_never_overwrites_an_edit_made_after_the_run_read_the_document() {
        let root = scratch("stale-run-save");
        let path = root.join("notes.dx");
        save(&path, &parse(NOTES)).expect("save");
        let ran_against = read(&path).expect("run reads");

        // The block is edited after the run loaded its copy.
        let edited = "::paragraph id=p\nedited text\n::end\n";
        save(&path, &parse(edited)).expect("edit");

        let stale = format!("{ran_against}\n");
        assert!(save_run_result(&path, &ran_against, &stale).is_err());
        assert_eq!(read(&path).expect("read"), edited, "the edit must survive");

        // Against the current text, the save goes through.
        save_run_result(&path, edited, edited).expect("fresh save");
    }

    #[test]
    fn reading_creates_nothing() {
        let root = scratch("pure-read");
        let path = root.join("notes.dx");
        fs::write(&path, NOTES).expect("write");

        let _ = read(&path).expect("resolve");
        assert!(
            !root.join(".doc/index.db").exists(),
            "resolving a document must not build a database"
        );
    }

    #[test]
    fn an_unresolvable_pointer_says_what_to_run() {
        let root = scratch("orphan");
        let path = root.join("orphan.dx");
        fs::write(&path, stub::render(NOTES)).expect("write stub");

        let error = read(&path).expect_err("should fail");
        assert!(error.contains("dx sync"), "{error}");
        // And never passes the pointer off as content.
        assert!(!error.contains("~ dx1"));
    }

    #[test]
    fn a_missing_file_explains_which_one() {
        let root = scratch("missing");
        let error = read(&root.join("nope.dx")).expect_err("should fail");
        assert!(error.contains("nope.dx"), "{error}");
    }

    #[test]
    fn saving_canonicalizes_sloppy_input() {
        let root = scratch("canonical");
        let path = root.join("messy.dx");
        save(&path, &parse("::heading level=2 id=h Hello ::end\n")).expect("save");
        assert_eq!(
            read(&path).expect("resolve"),
            "::heading level=2 id=h\nHello\n::end\n"
        );
    }

    #[test]
    fn listing_and_search_find_documents_through_the_store() {
        let root = scratch("search");
        save(&root.join("kubernetes.dx"), &parse(NOTES)).expect("k");
        save(
            &root.join("recipes.dx"),
            &parse("::paragraph id=p\nbread and soup\n::end\n"),
        )
        .expect("r");

        let listed = load_all(&root).expect("list");
        assert_eq!(listed.documents.len(), 2);
        assert!(listed.unresolved.is_empty());
        assert_eq!(listed.documents[0].relative, "kubernetes.dx");

        let hits = search(&root, "kubernetes", 10).expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].document.relative, "kubernetes.dx");
    }

    #[test]
    fn search_works_before_any_index_exists() {
        let root = scratch("search-no-index");
        fs::write(root.join("a.dx"), NOTES).expect("write");
        let hits = search(&root, "kubernetes", 10).expect("search");
        assert_eq!(hits.len(), 1);
    }

    /// A question whose answer lives in code used to miss entirely, and a miss is what sends a
    /// session back to grepping and reading whole files — the expensive route search exists to
    /// replace.
    #[test]
    fn search_reaches_source_files_and_names_the_lines_to_read() {
        let root = scratch("search-source");
        fs::write(root.join("a.dx"), NOTES).expect("write");
        fs::create_dir_all(root.join("src")).expect("dirs");
        fs::write(
            root.join("src/confine.rs"),
            "/// Wrap the command in a deny-by-default seatbelt profile.\npub fn confine() {}\n",
        )
        .expect("write");

        let hits = search(&root, "seatbelt profile", 5).expect("search");
        let hit = hits
            .iter()
            .find(|hit| hit.document.relative == "src/confine.rs")
            .expect("the code answers, so the code is found");
        assert!(
            hit.block.as_deref().is_some_and(|id| id.starts_with('L')),
            "a source hit names the lines to read, got {:?}",
            hit.block
        );
    }

    /// Reach is the whole value of the cheap route, so the languages a project is actually
    /// written in have to be in it. An Objective-C and Metal project was invisible to search
    /// until this list grew; a C project's Makefile still is, unless a name can be source too.
    /// First contact, measured: a reader asks in their own words and the project only
    /// speaks its own. The question has to reach the file that holds the answer even when
    /// no line in the repository is written the way the question was.
    #[test]
    fn a_question_asked_in_the_readers_words_reaches_the_file_written_in_the_projects() {
        let root = scratch("search-vocabulary");
        fs::write(root.join("a.dx"), NOTES).expect("write");
        fs::create_dir_all(root.join("src")).expect("dirs");
        fs::write(
            root.join("src/bitpack.c"),
            "uint64_t bitpack_getu(const uint64_t *w, int i) {\n    return w[i];\n}\n",
        )
        .expect("write");
        fs::write(
            root.join("src/audio.c"),
            "void render(float *samples) {\n    mix(samples);\n}\n",
        )
        .expect("write");

        let hits = search(&root, "how are weights packed", 5).expect("search");
        assert!(
            hits.iter()
                .any(|hit| hit.document.relative == "src/bitpack.c"),
            "the project writes `bitpack`, never `packed`: {:?}",
            hits.iter()
                .map(|hit| &hit.document.relative)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn search_reaches_the_languages_a_project_is_written_in() {
        let root = scratch("search-languages");
        fs::write(root.join("a.dx"), NOTES).expect("write");
        fs::create_dir_all(root.join("engine")).expect("dirs");
        fs::write(
            root.join("engine/backend_metal.m"),
            "// The Metal compute backend dispatches the xorpopcount kernel.\n",
        )
        .expect("write");
        fs::write(
            root.join("engine/Makefile"),
            "# Building needs the Xcode command line tools.\nall:\n\tclang -O3 backend_metal.m\n",
        )
        .expect("write");

        let metal = search(&root, "metal compute backend", 5).expect("search");
        assert!(
            metal
                .iter()
                .any(|hit| hit.document.relative == "engine/backend_metal.m"),
            "an .m file answers, so it must be reachable: {:?}",
            metal
                .iter()
                .map(|hit| &hit.document.relative)
                .collect::<Vec<_>>()
        );

        let build = search(&root, "Xcode command line tools", 5).expect("search");
        assert!(
            build
                .iter()
                .any(|hit| hit.document.relative == "engine/Makefile"),
            "a Makefile has no extension and is still source: {:?}",
            build
                .iter()
                .map(|hit| &hit.document.relative)
                .collect::<Vec<_>>()
        );
    }

    /// The parameter's contract is "Maximum hits" (`rust/doc-cli/src/mcp/tools.rs`), not
    /// "maximum hits per corpus" — `search` used to return up to `2 * limit` (`limit`
    /// documents plus `limit` source hits) whenever both corpora had enough matches, which
    /// silently broke that contract for any caller who trusted `--limit N` to mean N results.
    #[test]
    fn search_never_returns_more_than_the_limit_across_both_corpora() {
        let root = scratch("search-total-cap");
        for name in ["a", "b", "c"] {
            fs::write(
                root.join(format!("{name}.dx")),
                format!("# {name}\n\nrollout notes\n"),
            )
            .expect("doc");
        }
        fs::create_dir_all(root.join("src")).expect("dirs");
        for name in ["x", "y", "z"] {
            fs::write(
                root.join(format!("src/{name}.rs")),
                "// rollout notes\nfn rollout() {}\n",
            )
            .expect("source");
        }

        let hits = search(&root, "rollout", 2).expect("search");
        assert!(
            hits.len() <= 2,
            "limit is the caller's whole budget, not one per corpus: {hits:?}"
        );
    }

    /// Reported (`reports.dx`): grouping every document ahead of every source hit, regardless
    /// of score, buried a source file that answered a question none of the documents did
    /// behind several documents that only shared the question's ordinary words — past
    /// `--limit 5` in the report, so the answer never reached the caller. `cap_without_shutout`
    /// is what replaced the grouping; pinned directly with synthetic hits, the way
    /// `search_drops_hits_far_below_the_best_one` pins `drop_noise`, so the test states the
    /// rule rather than depending on a real corpus's exact BM25 arithmetic.
    #[test]
    fn cap_without_shutout_rescues_a_shut_out_corpus_without_moving_the_best_hits() {
        let hit = |relative: &str, score: f64| Hit {
            document: Loaded {
                path: PathBuf::from(relative),
                relative: relative.to_string(),
                document: parse("# A document\n"),
            },
            score,
            block: None,
            cites: Vec::new(),
        };

        let ranked = vec![
            hit("doc-1.dx", 9.0),
            hit("doc-2.dx", 8.0),
            hit("doc-3.dx", 7.0),
            hit("answer.rs", 6.0),
        ];

        let kept = cap_without_shutout(ranked, 3);
        let names: Vec<&str> = kept
            .iter()
            .map(|hit| hit.document.relative.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["doc-1.dx", "doc-2.dx", "answer.rs"],
            "the weakest document gives up its seat to the only code hit, which a naive \
             top-3-by-score slice would otherwise have shut out entirely"
        );
    }

    /// When the naive top slice already includes both corpora — the ordinary, common case —
    /// nothing should move: the rescue only ever fires on an actual shutout.
    #[test]
    fn cap_without_shutout_leaves_an_already_mixed_slice_alone() {
        let hit = |relative: &str, score: f64| Hit {
            document: Loaded {
                path: PathBuf::from(relative),
                relative: relative.to_string(),
                document: parse("# A document\n"),
            },
            score,
            block: None,
            cites: Vec::new(),
        };

        let ranked = vec![
            hit("answer.rs", 20.0),
            hit("doc-1.dx", 9.0),
            hit("doc-2.dx", 8.0),
            hit("doc-3.dx", 7.0),
        ];

        let kept = cap_without_shutout(ranked, 2);
        let names: Vec<&str> = kept
            .iter()
            .map(|hit| hit.document.relative.as_str())
            .collect();
        assert_eq!(names, vec!["answer.rs", "doc-1.dx"]);
    }

    /// A budget of one seat cannot represent two corpora, so the rescue must not fire — it
    /// would only empty the seat the better hit already earned.
    #[test]
    fn cap_without_shutout_never_empties_a_single_seat_budget() {
        let hit = |relative: &str, score: f64| Hit {
            document: Loaded {
                path: PathBuf::from(relative),
                relative: relative.to_string(),
                document: parse("# A document\n"),
            },
            score,
            block: None,
            cites: Vec::new(),
        };

        let kept = cap_without_shutout(vec![hit("doc-1.dx", 9.0), hit("answer.rs", 8.0)], 1);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].document.relative, "doc-1.dx");
    }

    /// A hit far below the best one matched an incidental word. Printing it costs the caller a
    /// paragraph to conclude what the score already said. The rule is tested on the ranking it
    /// governs rather than through BM25, so it pins the contract and not a scorer's arithmetic.
    #[test]
    fn search_drops_hits_far_below_the_best_one() {
        let hit = |relative: &str, score: f64| Hit {
            document: Loaded {
                path: PathBuf::from(relative),
                relative: relative.to_string(),
                document: parse("# A document\n"),
            },
            score,
            block: None,
            cites: Vec::new(),
        };

        let kept = drop_noise(vec![
            hit("answer.dx", 8.9),
            hit("related.dx", 6.2),
            hit("incidental.dx", 0.061),
        ]);

        assert_eq!(
            kept.iter()
                .map(|hit| hit.document.relative.as_str())
                .collect::<Vec<_>>(),
            vec!["answer.dx", "related.dx"],
            "a hit at 0.7% of the best answers nothing; one at 70% still might"
        );
    }

    /// The floor is a share of the best hit, so it can never empty a result set: whatever the
    /// scores are, the best one is always at 100% of itself.
    #[test]
    fn search_never_drops_the_best_hit() {
        let only = Hit {
            document: Loaded {
                path: PathBuf::from("only.dx"),
                relative: "only.dx".to_string(),
                document: parse("# A document\n"),
            },
            score: 0.0001,
            block: None,
            cites: Vec::new(),
        };
        assert_eq!(drop_noise(vec![only]).len(), 1);
    }

    /// The floor is relative, so a query whose every hit is weak keeps its whole ranking —
    /// a weak best answer is still the answer, and trimming it would leave the caller nothing.
    #[test]
    fn search_keeps_every_hit_when_they_are_all_equally_weak() {
        let root = scratch("search-weak");
        fs::write(
            root.join("one.dx"),
            "# One\n\nA note mentioning chunks once.\n",
        )
        .expect("write");
        fs::write(
            root.join("two.dx"),
            "# Two\n\nA note mentioning chunks once.\n",
        )
        .expect("write");

        let hits = search(&root, "chunks", 5).expect("search");
        assert_eq!(hits.len(), 2, "equal scores are all above a relative floor");
    }

    /// Documents and source are two bounded answers, documents first: a project's documents are
    /// written to answer questions, and letting a long source file crowd them out loses the
    /// better answer to the noisier one.
    #[test]
    fn search_caps_the_limit_and_still_rescues_a_corpus_it_would_otherwise_shut_out() {
        // Four source files each repeat the query three times — enough BM25 saturation to
        // outscore the document's single, plainer mention — so a pure top-2-by-score slice
        // would fill both seats from source and lose the document's only candidate entirely.
        let root = scratch("search-grouping");
        fs::write(root.join("a.dx"), NOTES).expect("write");
        fs::create_dir_all(root.join("src")).expect("dirs");
        for index in 0..4 {
            fs::write(
                root.join(format!("src/n{index}.rs")),
                "// kubernetes scheduling kubernetes scheduling kubernetes scheduling\n",
            )
            .expect("write");
        }

        let hits = search(&root, "kubernetes scheduling", 2).expect("search");
        assert_eq!(
            hits.len(),
            2,
            "limit is the caller's whole budget, not one per corpus: {hits:?}"
        );
        assert!(
            hits.iter().any(|h| h.document.relative == "a.dx"),
            "the document is its corpus's only candidate; a shutout would lose it: {hits:?}"
        );
        assert!(
            hits.iter().any(|h| !h.document.relative.ends_with(".dx")),
            "source is not crowded out either — it is what earned the best score here: {hits:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn documents_still_resolve_when_the_medium_is_read_only() {
        // The dev.dx sandbox mounts the repository read-only; so does a checkout on
        // mounted media. A store that cannot be *written* must still answer reads —
        // this once fell through to the packs silently, then (part 57) errored instead;
        // both were wrong.
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("read-only-medium");
        let path = root.join("notes.dx");
        save(&path, &parse(NOTES)).expect("save");

        let mut locked = Vec::new();
        for entry in [root.join(".doc"), root.join(".doc/index.db")] {
            let mut permissions = fs::metadata(&entry).expect("meta").permissions();
            permissions.set_mode(if entry.is_dir() { 0o555 } else { 0o444 });
            fs::set_permissions(&entry, permissions).expect("lock");
            locked.push(entry);
        }

        let resolved = read(&path);
        let listed = load_all(&root);

        // Unlock before asserting so a failure does not leave scratch undeletable.
        for entry in locked {
            let mut permissions = fs::metadata(&entry).expect("meta").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&entry, permissions).expect("unlock");
        }

        assert_eq!(resolved.expect("a read-only store still answers"), NOTES);
        assert_eq!(
            listed.expect("a read-only listing works").documents.len(),
            1
        );
    }

    #[test]
    fn remove_forgets_a_stored_document_and_sync_does_not_bring_it_back() {
        let root = scratch("rm-stored");
        let path = root.join("notes.dx");
        save(&path, &parse(NOTES)).expect("save");

        let removed = remove(&path).expect("remove");
        assert!(removed.stored, "the store held it");
        assert!(!path.exists(), "the stub went with it");
        assert!(read(&path).is_err(), "nothing resolves any more");

        let report = sync(&root).expect("sync");
        assert!(report.restored.is_empty(), "a deliberate delete sticks");
        assert!(load_all(&root).expect("list").documents.is_empty());
    }

    #[test]
    fn remove_deletes_a_plain_file_nothing_adopted() {
        let root = scratch("rm-plain");
        let path = root.join("loose.dx");
        fs::write(&path, NOTES).expect("write");

        let removed = remove(&path).expect("remove");
        assert!(!removed.stored);
        assert!(removed.file);
        assert!(!path.exists());
    }

    #[test]
    fn remove_of_nothing_says_there_is_nothing() {
        let root = scratch("rm-nothing");
        let error = remove(&root.join("ghost.dx")).expect_err("nothing there");
        assert!(error.contains("nothing to remove"), "{error}");
    }

    #[test]
    fn remove_in_a_fresh_clone_deletes_from_the_packs_too() {
        // Stubs and packs committed, index.db absent: rm must register the deletion in
        // the store it builds, or the next sync would restore the document.
        let root = scratch("rm-fresh-clone");
        let path = root.join("notes.dx");
        save(&path, &parse(NOTES)).expect("save");
        fs::remove_file(root.join(".doc/index.db")).expect("drop index");

        let removed = remove(&path).expect("remove");
        assert!(removed.stored, "the packs held it");
        assert!(!path.exists());

        let report = sync(&root).expect("sync");
        assert!(report.restored.is_empty(), "the deletion held through sync");
        assert!(load_all(&root).expect("list").documents.is_empty());
    }

    #[test]
    fn a_listing_reports_what_it_cannot_resolve_instead_of_hiding_it() {
        let root = scratch("listing-unresolved");
        save(&root.join("good.dx"), &parse(NOTES)).expect("save");
        // A pointer whose content is in no store or pack: the ghost a silent skip hides.
        fs::write(
            root.join("orphan.dx"),
            stub::render("::paragraph id=p\nelsewhere\n::end\n"),
        )
        .expect("write stub");

        let listing = load_all(&root).expect("list");
        assert_eq!(listing.documents.len(), 1);
        assert_eq!(listing.documents[0].relative, "good.dx");
        assert_eq!(listing.unresolved.len(), 1);
        assert_eq!(listing.unresolved[0].0, "orphan.dx");
        assert!(
            listing.unresolved[0].1.contains("dx sync"),
            "the error says what to run"
        );
    }

    #[test]
    fn a_subdirectory_listing_still_answers_from_the_workspace_store() {
        let root = scratch("scoped-listing");
        save(&root.join("docs/inside.dx"), &parse(NOTES)).expect("save");
        save(&root.join("outside.dx"), &parse(NOTES)).expect("save");
        // Drop the stub: only the workspace store at the root knows this document now.
        fs::remove_file(root.join("docs/inside.dx")).expect("drop stub");

        let listing = load_all(&root.join("docs")).expect("list");
        let paths: Vec<&str> = listing
            .documents
            .iter()
            .map(|entry| entry.relative.as_str())
            .collect();
        assert_eq!(
            paths,
            ["docs/inside.dx"],
            "the store answers, the scope holds"
        );
    }

    #[test]
    fn a_subdirectory_search_scopes_the_store_answer() {
        let root = scratch("scoped-search");
        save(&root.join("docs/inside.dx"), &parse(NOTES)).expect("save");
        save(&root.join("outside.dx"), &parse(NOTES)).expect("save");

        let hits = search(&root.join("docs"), "kubernetes", 10).expect("search");
        let paths: Vec<&str> = hits
            .iter()
            .map(|hit| hit.document.relative.as_str())
            .collect();
        assert_eq!(paths, ["docs/inside.dx"]);
    }

    #[test]
    fn sync_adopts_plain_text_and_leaves_a_pointer() {
        let root = scratch("sync");
        let path = root.join("adopted.dx");
        fs::write(&path, NOTES).expect("write");

        let report = sync(&root).expect("sync");
        assert_eq!(report.ingested, vec!["adopted.dx".to_string()]);
        assert!(stub::is_stub(&fs::read_to_string(&path).expect("read")));
        assert_eq!(read(&path).expect("resolve"), NOTES);
    }

    #[test]
    fn the_workspace_root_is_the_nearest_marked_ancestor() {
        let root = scratch("root-detect");
        let nested = root.join("a/b");
        fs::create_dir_all(&nested).expect("dirs");
        assert_eq!(workspace_root(&nested.join("c.dx")), root);
        assert_eq!(workspace_root(&root), root);
    }

    #[test]
    fn document_dir_is_where_a_blocks_relative_paths_resolve() {
        assert_eq!(document_dir(Path::new("/a/b/c.dx")), PathBuf::from("/a/b"));
        assert_eq!(document_dir(Path::new("c.dx")), PathBuf::from("."));
    }

    /// Each `doc-core` fixture input and the repository document it mirrors.
    ///
    /// The round-trip corpus in `doc-core/tests/fixtures` is hermetic plain text (the
    /// store's walker never adopts a `fixtures` directory), while the documents it mirrors
    /// live in this repository's store as pointers. This crate is the one that can resolve
    /// them, so the drift guard lives here: refreshing an example is a deliberate
    /// two-file change, never a silent divergence.
    const FIXTURE_MIRRORS: &[(&str, &str)] = &[
        ("welcome.input.dx", "examples/welcome.dx"),
        ("tutorial.input.dx", "examples/tutorial.dx"),
        ("showcase.input.dx", "examples/showcase.dx"),
        ("block-reference.input.dx", "examples/block-reference.dx"),
    ];

    #[test]
    fn every_fixture_input_still_matches_the_document_it_mirrors() {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("the crate sits two levels below the repository root");
        let fixtures = repository.join("rust/doc-core/tests/fixtures");

        for (fixture, source) in FIXTURE_MIRRORS {
            let resolved = read(&repository.join(source))
                .unwrap_or_else(|error| panic!("could not resolve {source}: {error}"));
            let copy = fs::read_to_string(fixtures.join(fixture))
                .unwrap_or_else(|error| panic!("fixture {fixture} is missing: {error}"));
            assert_eq!(
                copy, resolved,
                "rust/doc-core/tests/fixtures/{fixture} has drifted from {source}; copy the \
                 document over it and re-check the .expected.dx output"
            );
        }
    }

    #[test]
    fn write_text_is_for_output_that_is_not_a_document() {
        let root = scratch("raw-write");
        let path = root.join("out/page.html");
        write_text(&path, "<p>hi</p>").expect("write");
        assert_eq!(fs::read_to_string(&path).expect("read"), "<p>hi</p>");
    }

    #[test]
    fn the_first_write_in_a_fresh_worktree_restores_the_index_instead_of_emptying_the_pack() {
        // What a `git worktree add` hands you: the committed pack, the pointers, and no
        // index. The write used to build an empty store and export it over the pack, which
        // is how a second document became a pointer naming content nothing held.
        let root = scratch("fresh-worktree");
        save(&root.join("kept.dx"), &parse(NOTES)).expect("first document");
        save(&root.join("edited.dx"), &parse(NOTES)).expect("second document");
        let (pack_path, _) = pack::paths(&root);
        let committed = fs::read(&pack_path).expect("the pack is committed");

        fs::remove_file(root.join(".doc/index.db")).expect("worktrees carry no index");
        for leftover in [".doc/index.db-wal", ".doc/index.db-shm"] {
            let _ = fs::remove_file(root.join(leftover));
        }
        fs::write(&pack_path, &committed).expect("restore the committed pack");

        save(
            &root.join("edited.dx"),
            &parse(&NOTES.replace("kubernetes scheduling notes", "rewritten in the worktree")),
        )
        .expect("the write lands rather than refusing");

        assert!(
            read(&root.join("kept.dx"))
                .expect("kept.dx still resolves")
                .contains("kubernetes"),
            "the document nobody touched must survive the first write"
        );
        assert!(
            read(&root.join("edited.dx"))
                .expect("edited.dx resolves")
                .contains("rewritten in the worktree"),
            "the edit must be what the pointer names"
        );
    }

    /// What this pins: the stub and the pack are two files and git will move one without the
    /// other — a `git checkout -- .doc/repo.dxcp` to unblock a merge leaves a pointer naming
    /// content no pack on this machine has. Git calls that state clean; only dx can see it is
    /// not. It is recoverable, because the pack is committed and git keeps every version.
    #[test]
    fn sync_recovers_a_pointer_whose_content_only_git_still_has() {
        let root = scratch("stranded-pointer");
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

        save(&root.join("notes.dx"), &parse(NOTES)).expect("first version");
        git(&["add", "-A"]);
        git(&["commit", "-qm", "one"]);

        let edited = NOTES.replace("kubernetes scheduling notes", "The only copy of this.");
        save(&root.join("notes.dx"), &parse(&edited)).expect("second version");
        git(&["add", "-A"]);
        git(&["commit", "-qm", "two"]);
        let stub_line = fs::read_to_string(root.join("notes.dx")).expect("pointer");

        // The store goes back a commit and the pointer does not — the reported failure.
        assert!(git(&["checkout", "HEAD~1", "--", ".doc/repo.dxcp"]));
        fs::write(root.join("notes.dx"), &stub_line).expect("pointer stays where it was");
        fs::remove_file(root.join(".doc/index.db")).expect("index goes with the packs");
        for leftover in [".doc/index.db-wal", ".doc/index.db-shm"] {
            let _ = fs::remove_file(root.join(leftover));
        }
        assert!(
            read(&root.join("notes.dx")).is_err(),
            "nothing on this machine holds what the pointer names"
        );

        sync(&root).expect("sync");

        assert!(
            read(&root.join("notes.dx"))
                .expect("recovered from the pack git still has")
                .contains("The only copy of this."),
            "the version the pointer named is the version that comes back"
        );
    }

    /// What git writes into a `.dx` path it could not merge: two whole blocks, interleaved.
    const HALF_MERGED: &str = "::heading level=1 id=title\nAlpha\n::end\n\n\
         <<<<<<< ours\n::paragraph id=intro\nOurs kept the intro.\n::end\n\
         =======\n::paragraph id=intro\nTheirs rewrote the intro.\n::end\n\
         >>>>>>> theirs\n";

    #[test]
    fn a_half_merged_file_is_refused_rather_than_parsed_into_blocks_it_does_not_have() {
        let root = scratch("half-merged-read");
        let path = root.join("a.dx");
        fs::write(&path, HALF_MERGED).expect("what git left");

        let error = read(&path).expect_err("a conflict is nobody's document yet");
        assert!(error.contains("merge git could not finish"), "{error}");
        assert!(
            error.contains("dx sync"),
            "the sentence says what to do: {error}"
        );

        // The window that still answers hands back exactly what git wrote — the `>` run in the
        // closing marker included, which a parse turns into a quote block one `>` shorter.
        let seen = half_merged_text(&path).expect("the conflict is readable as text");
        assert_eq!(seen, HALF_MERGED);
    }

    #[test]
    fn a_half_merged_file_cannot_have_one_side_edited_away() {
        let root = scratch("half-merged-edit");
        let path = root.join("a.dx");
        fs::write(&path, HALF_MERGED).expect("what git left");

        // `intro` is an id the conflict appears to offer twice. Every block edit reads first,
        // so the refusal reaches all of them before anything is stored.
        let error = read(&path).expect_err("no block of this file is addressable");
        assert!(error.contains("drop a side"), "{error}");

        assert_eq!(
            fs::read_to_string(&path).expect("still there"),
            HALF_MERGED,
            "the file git left is untouched — no pointer, no adopted half"
        );
    }

    #[test]
    fn a_document_that_is_merely_about_conflict_markers_still_reads() {
        let root = scratch("half-merged-prose");
        let path = root.join("a.dx");
        // Marker runs mid-line are prose, and a body line may carry one when escaped. A format
        // that could not document its own merge driver would be the wrong format for this.
        let prose = "::paragraph id=p\nGit writes ======= between the sides.\n::end\n";
        fs::write(&path, prose).expect("plain text");
        assert_eq!(read(&path).expect("prose is not a conflict"), prose);
        assert!(half_merged_text(&path).is_none());
    }

    #[test]
    fn search_in_a_sparse_worktree_finds_a_tracked_file_that_is_not_checked_out() {
        // A sparse worktree has only the files its agent changes on disk; the rest of the
        // repository must still answer a search, read from git and marked not checked out.
        let root = scratch("sparse-search");
        let git = |arguments: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(arguments)
                .output()
                .expect("git runs");
            assert!(status.status.success(), "git {arguments:?}: {status:?}");
        };
        git(&["init", "-q"]);
        fs::write(root.join("kept.rs"), "fn kept() {}\n").expect("kept");
        fs::write(root.join("excluded.rs"), "fn zanzibarquux() {}\n").expect("excluded");
        git(&["add", "kept.rs", "excluded.rs"]);
        git(&["commit", "-q", "-m", "seed"]);
        git(&["sparse-checkout", "init", "--no-cone"]);
        git(&["sparse-checkout", "set", "/kept.rs"]);
        assert!(
            !root.join("excluded.rs").exists(),
            "sparse checkout dropped it"
        );

        let hits = search(&root, "zanzibarquux", 5).expect("search");
        assert!(
            hits.iter()
                .any(|hit| hit.document.relative == "excluded.rs"),
            "a tracked file that is not on disk must be searchable: {:?}",
            hits.iter()
                .map(|hit| &hit.document.relative)
                .collect::<Vec<_>>()
        );
        assert!(is_not_checked_out(&root, "excluded.rs"));
        assert!(!is_not_checked_out(&root, "kept.rs"));
        let text = not_checked_out_text(&root, "excluded.rs").expect("blob");
        assert!(text.contains("zanzibarquux"), "{text}");
        // And a pointer-free read of the path answers with that text, not "no file".
        assert!(read(&root.join("excluded.rs"))
            .expect("read")
            .contains("zanzibarquux"));
    }
}
