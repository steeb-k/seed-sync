# Vendored, patched dependencies

Two crates.io crates are vendored here and patched in place, wired in via
`[patch.crates-io]` in the workspace `Cargo.toml`. Each carries fixes for
upstream bugs that bit us at fleet scale.

**Every patch site is marked with a literal `SEED-SYNC PATCH` comment** — that
string is the reliable way to find them all:

```bash
grep -rn "SEED-SYNC PATCH" vendor/
```

Current state (verified 2026-07-24):

| Crate | Version | Hunks | Issue | Upstream status |
|-------|---------|-------|-------|-----------------|
| `iroh-blobs` | 0.103.0 | 3 | known-issues #25, #9, #38 | unfixed on `main` |
| `iroh-docs` | 0.101.0 | 3 | known-issues #5; sync close on iroh 1.7 | unfixed on `main` |

Issue numbers are the **current** `docs/known-issues.md` numbering. That doc was
renumbered at some point and older source comments still cite the pre-renumber
ids (they say #11 and #7 for what is now #9 and #5) — cross-reference by title,
not by number.

---

## iroh-blobs 0.103.0 — Windows cross-volume reference export (hunk 1 of 3)

**Why:** `ExportMode::TryReference` (used so a viewer references its mirror file
instead of keeping a second copy) moves the owned blob with `std::fs::rename` and
only falls back to a copy when the OS error is `EXDEV` (unix, 18). On Windows a
cross-volume move returns `ERROR_NOT_SAME_DEVICE` (17), which upstream didn't
match, so the export failed and a viewer whose mirror was on a different drive
than its data dir kept the content twice. See known-issues #25.

**The patch** (`src/store/fs.rs`, in `export_path_impl`): also treat error 17 as a
cross-volume move so it falls back to copy + sets the entry to `External`. The now-
redundant owned `.data` is then reclaimed by `seed-core`'s reclaim-retry queue
(it can't be deleted until iroh releases the file handle, ~3 s later on Windows).

Inert on Linux/macOS (they hit 18, already handled).

**Status:** still unfixed on upstream `main` (re-check before re-vendoring).

## iroh-blobs 0.103.0 — bounded provider accept loop (hunk 2 of 3)

**Why:** `handle_connection` (`src/provider.rs`) spawns one detached task per
inbound request stream with no cap, so a fleet's swarm retry storm piles
unbounded stream tasks and send buffers onto a serving node. Soak-observed OOM
aborts. Defense-in-depth for known-issues #9.

**The patch:** `MAX_STREAMS_PER_CONNECTION = 16`; the accept loop holds a
semaphore permit for each in-flight stream so QUIC flow control pushes back
instead of the node buffering without limit. 16 matches one full swarm's part
fan-out on the requesting side.

**Status:** still unfixed on upstream `main` (re-check before re-vendoring).

## iroh-blobs 0.103.0 — a poisoned in-memory handle recovers (hunk 3 of 3)

**Why:** each hash's in-memory `BaoFileHandle` (`src/store/fs/bao_file.rs`) goes
`Poisoned` in two ways, and upstream never leaves that state for the life of the
handle. (1) Loading the entry failed — typically an owned `data/<hash>.data` that
is gone while the DB still says `Complete`. (2) The entity's idle `persist`
(`ActiveEntityState::persist`, `fs.rs`) does `guard.take()`, which leaves **every**
state Poisoned, on the assumption that the entity manager recycles and resets the
handle immediately afterwards — but `recycle` is skipped whenever anything else
still holds a reference (a peer's `observe` stream, an in-flight export), so a
handle that is being *used* is exactly the one that stays poisoned. From then on
every `export_bao` fails with "poisoned storage" and the provider resets each
peer's stream with `ERR_INTERNAL`, while `Blobs::has` (a DB read) keeps saying
yes. Observed in the field as one member refusing 44 files it held on disk, for
hours, to two members retrying every pass. See known-issues #38.

**The patch** (four sites, all marked `SEED-SYNC PATCH`):
- `fs.rs` `load()`: `Poisoned` reloads from the DB on the next use, like `Initial`.
- `fs.rs` `finish_import_impl`: an import over a *poisoned* handle **replaces**
  the DB entry (`db.set`) instead of merging into it (`update`). The merge rule
  (`DataLocation::union`) keeps `Owned` over `External` — "owned needs to win,
  since it has an associated file" — so re-importing the file by reference left
  the DB pointing at the owned data file that no longer existed, and every reload
  failed again. Only taken when the existing entry was unreadable.
- `bao_file.rs` `BaoFileHandle::complete`: a completed import supersedes a
  poisoned handle (a reload of a truly broken entry poisons it again right before
  `finish_import` runs, and the import's data + outboard are valid by construction).
- `bao_file.rs` `BaoFileStorage::bitfield`: an empty bitfield for `Poisoned`
  instead of a panic — `observe` on a still-broken entry otherwise panicked the
  store's actor thread and took every later store operation down with it.
Tier-1 test: `crates/seed-core/tests/serve_repair.rs` (both tests fail without it,
with "poisoned storage" on the post-repair export).

**Status:** unfixed on upstream `main` (re-check before re-vendoring).

## iroh-docs 0.101.0 — sync-actor / LiveActor deadlock (2 hunks)

**Why:** the single-threaded docs sync actor deadlocked against the LiveActor at
fleet scale. Per-insert event emission *awaited* a bounded subscriber channel
while holding the actor thread, and the LiveActor that drains that channel polled
`biased;` toward an inbox whose handlers re-enter the sync actor. Under a
divergence-driven sync-report storm this froze the actor permanently; every doc
read (`get_one` / `get_many` / `open` / `subscribe`) queued behind it forever.
See known-issues #5 — 10 of 28 fleet nodes wedged before the fix, 0 after.

**The patches:**
- `src/sync.rs`, `Subscribers::send`: `try_send` with the event dropped on a full
  channel (slow consumer) instead of awaiting a bounded `send` across all
  subscribers. Also drops the then-unused `IterExt` import.
- `src/engine/live.rs`, `LiveActor::run_inner`: remove `biased;` from the
  `tokio::select!` so `replica_events_rx` drainage can't be starved by the inbox.

The app keeps a backstop regardless: `DOC_READ_TIMEOUT_SECS = 120` in
`seed-core`, so a future actor stall degrades instead of wedging.

**Status:** still unfixed on upstream `main` (re-check before re-vendoring).

## iroh-docs 0.101.0 — every outgoing sync reported as failed on iroh 1.7 (1 hunk)

**Why:** `connect_and_sync` and `handle_connection` (`src/net.rs`) end a sync by
calling `read_to_end(0)` on the receive stream, to wait for the peer to finish.
Since noq 1.7 (iroh 1.7), that call returns `ReadError::ClosedStream` for a
stream that has already been read to its end; before, it returned an empty read.
The dialing side's `run_alice` always reads to the end, so every outgoing sync
came back as `Failed to close connection: closed stream` after its data had been
exchanged and stored. The live engine logs that as `sync failed` and skips the
two things it does after a good sync: registering the peer as useful for the
document, and broadcasting a sync report to its neighbors.

**The patch:** a `drain_finished` helper used at both call sites. It treats
`ClosedStream` from that final read as success and passes every other error on.

**Status:** unfixed on upstream `main` (2026-12-23), which still requires
`iroh = "1"` and has not been run against 1.7. Seen first in Nullgate 0.9.0,
about four warnings a minute with two peers.

---

## Re-vendoring checklist

These are crates.io tarballs unpacked verbatim, then patched — there is no git
history to merge against, so a bump is a re-apply, not a rebase.

1. Check whether the bug is fixed upstream first: read the patch site on
   upstream `main`. **If it's fixed, drop the vendored crate entirely** rather
   than carrying a dead patch. That is what happened to `vendor/iroh`: its one
   hunk (the `pending_open_paths` queue,
   [iroh#4390](https://github.com/n0-computer/iroh/issues/4390)) was fixed in
   iroh 1.4.0, and seed-sync 0.10.0 moved to iroh 1.7 from crates.io.
2. Download and unpack the new version:
   ```bash
   curl -sL https://static.crates.io/crates/iroh-blobs/iroh-blobs-<VER>.crate | tar xz
   ```
3. Diff the old vendored tree against the *old* stock tarball to confirm you know
   every hunk you are carrying (should match `grep -rn "SEED-SYNC PATCH"`).
4. Replace the tree, preserving the `.cargo-ok` marker, and re-apply each hunk.
5. Verify the result is stock + your hunks and nothing else:
   ```bash
   diff -rq iroh-blobs-<VER> vendor/iroh-blobs    # expect only .cargo-ok + patched files
   diff -u  iroh-blobs-<VER>/src/.../file.rs vendor/iroh-blobs/src/.../file.rs
   ```
6. Bump the version in this README's table and in the `[patch.crates-io]` comment
   block in the workspace `Cargo.toml`.
7. `cargo tree -d` — confirm a single `iroh-base` resolves.
8. Re-verify the semver-exempt API surface we build against
   (`unstable-custom-transports` → `PathSelector`, `unstable-net-report` →
   `net_report()`); see `docs/iroh-1.0-api-notes.md`.
9. Run the acceptance gate (`scripts/test-acceptance.ps1`), and for any change
   touching the `iroh` version or the provider loop, a fleet soak — these patches
   exist because of failures that only appear at scale.
