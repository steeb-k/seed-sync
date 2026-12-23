# Known issues

Bugs and design caveats in the sync engine, found by audit and by the
production-readiness soaks. Each entry records where it lives, what went wrong,
why, and the fix or current disposition.

| # | Issue | Status |
|---|-------|--------|
| 1–4 | audit fixes (lock-across-await, lost deep-verify, rescan thrash, empty-marker LWW) | fixed |
| 5 | reconcile/startup wedge under fleet pressure (iroh-docs actor deadlock) | fixed (vendored iroh-docs patch + doc-read timeouts) |
| 6 | silent download wedges at multi-GB scale | fixed via #5 + #9 (watchdog retained) |
| 7 | presence mesh fragmentation at ~28 members | fixed (subset rejoin) |
| 8 | OutOfSync doc-resync storm (O(N²) sessions) | fixed (bounded kicks) |
| 9 | unbounded iroh path-retry queue → OOM abort | fixed (vendored iroh patch) |
| 10 | multi-master delete resurrected by a still-seeding master | fixed (timestamped tombstones + `replica_seen` publish gate) |
| 11 | iroh-docs `del` is prefix deletion (prefix-nested filenames collide) | design note (latent, rare, self-healing) |
| 12 | LWW: local mtime vs doc record timestamp (publish-lag/skew sensitive) | design note |
| 13 | master-side in-place corruption propagates (master = source of truth) | design note (now WARNs on the corruption signature) |
| 14 | replicated ignore-list *content* never reaches peers (silent local fallback) | fixed (key-encoded `\x00i/` list) |
| 15 | doc writes during a virgin replica's initial sync churn the session | fixed (ignore publish now gated like the member registry) |
| 16 | cold-join bootstrap was a single creator endpoint id | fixed (share-key pkarr rendezvous + remembered members) |
| 17 | a fully-partitioned node reports `Healthy 100%` | fixed (`ShareStatus::NoPeers`) |
| 18 | a locked OS keystore silently demotes a master to viewer, reverting edits | fixed (held inert + auto-retry) |
| 19 | a just-joined member's empty replica trips false `OutOfSync` | fixed (advertise unknown until the replica is seen) |
| 20 | in-place file overwrite re-downloaded the blob twice | fixed |
| 21 | large downloads never resume after suspend/resume | fixed (Linux logind + Win/macOS wall-clock-gap watchdog) |
| 22 | blob store never garbage-collects; store grows unbounded | fixed (hourly daemon GC pass, replica-derived live set) |
| 23 | fleet-wide silent isolation (phantom liveness + dead presence overlay) | fixed |
| 24 | empty directories are not mirrored (files-only manifest) | design note |
| 25 | cross-volume viewer dedup left a 2× copy on Windows | fixed (vendored iroh-blobs patch) |
| 26 | settings IPC is a stub the GUI never calls | deferred |
| 27 | presence is unsigned — name/health/fingerprint spoofable by members | accepted risk (v1) |
| 28 | full stat-walk per share every reconcile tick | design note (measure, then adaptive backoff) |
| 29 | swarm deadline is fixed regardless of blob size | design note |
| 30 | a file written *during* a reconcile pass stops propagating (settled-signature absorb) | fixed |
| 31 | the OS keystore is per-user, but the share DB is machine-wide (service↔user split) | design note |
| 32 | a full OS credential store silently downgrades a master seed to plaintext DB | design note |
| 33 | the hourly GC sweep drops every node to `Syncing 98%` permanently | **open** (pre-existing; no data impact) |
| 34 | a removed or paused share keeps reconciling: the in-flight pass writes files, dials peers and stalls every other share | fixed (cancellable passes + hard pass timeout) |
| 35 | a flapping share disarms the #23 self-heal ladders (episode clocks reset on every blip) | fixed (hysteretic `EpisodeClock`) |
| 36 | a long-running endpoint stops reaching a live member; the #23/#35 ladders cannot heal it | fixed (in-process transport rebuild ladder) — pending field confirmation |
| 37 | a share whose folder is on a removed drive kills the daemon on every start, silently (exit 0) | fixed (held inert as `FolderMissing`, never recreated, auto-resume; real exit code to the SCM) |
| 38 | a member lists a blob it cannot serve, reads 100%, and refuses every peer's fetch of it forever | fixed (health proves servability with a read; a refused fetch triggers a re-import from disk) |

Two vendored crates carry upstream fixes (`vendor/iroh-blobs`, `vendor/iroh-docs`
— see `vendor/README.md` for the per-hunk detail and the re-vendor checklist, and
`[patch.crates-io]` in the workspace `Cargo.toml`). Their five hunks were unfixed
on upstream `main` when last checked (2026-07-24). A third, `vendor/iroh`, carried
#9's fix until 0.9.x; upstream fixed that in iroh 1.4.0
([iroh#4390](https://github.com/n0-computer/iroh/issues/4390)) and 0.10.0 takes
iroh 1.7 from crates.io. **Before re-vendoring at a new version, re-check each patch site
upstream** — a hunk that has been fixed there should be dropped, not carried
forward. The divergence-detection design lives in `divergence-detection.md`.

**Numbering caveat:** this doc was renumbered. Source comments and some
`Cargo.toml` history cite the pre-renumber ids — notably #11 for what is now #9
(the OOM) and #7 for what is now #5 (the docs actor deadlock). Cross-reference by
title, not by number.

---

## 1. Engine lock held across a network await in the divergence self-heal

`resync_diverged_docs` looped over out-of-sync shares awaiting
`doc.start_sync(peers)` — a network op — while holding the engine mutex, because
the `MutexGuard` from `engine.lock().await` lived for the whole expression. So
reconcile and IPC/GUI calls could stall for as long as the self-heal dials took,
and the stall landed exactly when the mesh was already unhappy. This was the one
place in `reconcile_loop` that broke its otherwise-consistent "build a small
value under a brief lock, then await off-lock" discipline. It was the root cause
of the macOS "a freshly-added share never syncs and reads Healthy 100%" report:
a hung `start_sync` froze the reconcile loop until a restart.

Fixed by splitting `resync_diverged_docs` into `Engine::diverged_doc_resyncs()`
(collects `(share_id, doc, peers)` jobs under a brief lock, no await) and a
`DocResync` step that runs `start_sync` off-lock, mirroring `presence_rejoins`.
`AddShare` got the same treatment (`add_share_open` + `DocResync::start`), and
`open_share` no longer dials under the lock.

## 2. A scheduled deep-verify could be silently lost to a race

The force to deep-verify was expressed by zeroing `last_quick_sig` so the next
`run()` would see a signature change and do a full scan. But a reconcile job
captured `last_quick_sig` at build time and `finish_reconcile` unconditionally
wrote back its own `new_quick_sig`. If `periodic_deep_verify` (every ~6 s) or
`request_deep_verify` fired while a job was in flight, the `= 0` was overwritten
by that job's commit — and that job had not deep-verified. In-place corruption
with unchanged (size, mtime) survived, and because `last_deep_verify` had already
advanced, the share wouldn't re-arm for ~4 h.

Fixed by making the force explicit and finish-safe: a `ShareState.force_deep_verify`
flag carried into the job as `ReconcileJob.force_scan`, cleared only when a forced
outcome commits. `last_deep_verify` now advances on completion, not on request.

## 3. Self-heal re-hashed the whole folder every 60 s while OutOfSync

While a share stayed `OutOfSync`, the self-heal re-hashed every file and ran a
full reconcile on a 60 s cadence (`DIVERGENCE_RESCAN_MIN_SECS`). On the intended
workload — multi-GB shares, ISOs — that was heavy and sustained. Worse, a viewer
merely *slow* to receive a doc update (large manifest, slow link) could trip
`OutOfSync` without any corruption and thrash-rehash every minute until the doc
caught up, degrading the responsiveness the self-heal was meant to restore.

Fixed by dropping the 60 s rescan. While diverged, healing now rides the cheap
paths (per-tick blob re-materialization plus the daemon's ~6 s doc-resync kicks)
and escalates to at most one forced deep verify per divergence episode, after
10 min diverged (`DIVERGENCE_DEEP_VERIFY_SECS = 600`), with the latch cleared on
re-agreement.

## 4. Empty-marker vs content-entry for one path resolved by key-sort, not LWW

`read_remote_files` merges two key namespaces into one logical path: the content
key `P` and the empty-file marker `\x00e/P` both land in `out[P]`. Within one
author they stay mutually exclusive, but across two masters a path can have a live
content entry from author B and a live empty marker from author A at once. `out[P]`
was then decided by the `get_many` stream order, not by record timestamp — so the
empty↔non-empty resolution ignored LWW, and if stream order differed across
members the `manifest_fp` could differ, producing a false `OutOfSync`.

Fixed: `insert_remote_lww` resolves content-vs-marker for one path by record `ts`
(newer wins) with a deterministic tie-break (content over marker, then hash bytes),
never stream order, so identical docs always fingerprint identically. Unit-tested
both insertion orders and ties; a cross-author loopback test ships with the
multi-master suite.

## 5. Recovery after an unclean shutdown mid-sync could wedge

Observed in the fullsize and fleet soaks (2026-07-07): after a hard reboot
mid-sync, nodes restarted and served IPC but no first reconcile pass ever
committed (health stuck at the provisional 0 %, near-zero CPU, no log output);
queued downloads finished and then transfer stalled fleet-wide. A cold-start
variant hit 3 of 28 fresh nodes with no recovery involved. The common precondition
was a first reconcile under live pressure from a large peer set.

Root cause (phase-watchdog data + an iroh-docs code audit): all replica ops —
queries, opens, subscribes, and every inbound sync session's message processing —
serialize through one actor thread with a bounded action FIFO. During a sync
insert the actor emits subscriber events with an awaited bounded-channel send
while holding the actor thread; the `LiveActor` that consumes those events polls
`biased;` with its inbox first, and inbox handlers call back into the sync actor
and await its reply. Under a divergence-driven sync-report storm the event buffer
fills, the sync actor blocks mid-insert, the LiveActor is stuck waiting on the
frozen actor — a hard deadlock. Every later `get_one`/`open`/`subscribe` queues
behind it while IPC, gossip, and blobs stay healthy.

Fixed with two vendored iroh-docs hunks — `Subscribers::send` uses `try_send` and
drops the event when a subscriber is full (never blocks the actor thread), and the
LiveActor select drops `biased;` so event drainage can't be starved — plus an
app-side backstop: the reconcile pass's two doc reads are bounded by
`DOC_READ_TIMEOUT_SECS = 120`, so a wedged read fails the pass cleanly and retries
next tick. Verified by fleet soaks (0 wedges vs 10/28 before).

## 6. Content downloads could wedge silently at multi-GB / multi-peer scale

In the fullsize soak (2026-07-07), four of five receiving nodes sat at 0–5 % for
2.5 h with zero transport errors logged; only the viewer paused and resumed
mid-run (which aborts and re-queues downloads) reached 100 %. The in-flight map
dedupes by hash and clears only when a download task settles, so a wedged future
blocked its blob's re-queue forever.

The underlying causes were #5 (the iroh-docs actor deadlock) and #9 (the iroh
path-retry queue collapse) as seen from the download path; both are fixed and the
signature no longer reproduces. Retained as a safety net:
`Engine::abort_stalled_downloads` aborts any download in flight longer than
`DOWNLOAD_STALL_ABORT_SECS` (15 min); the next reconcile re-queues it and verified
chunks resume from disk, converting a permanent stall into a bounded hiccup.

## 7. Presence mesh fragmented at fleet scale (~28 members)

In the fleet soak (3 masters + 25 viewers, 2026-07-07) per-node membership was
wildly uneven and never converged (nodes saw 1/28 … 25/28 online); content spread
starved on the fragmented rosters, and slow doc propagation produced widespread
`OutOfSync`. Presence worked all-to-all at ≤8 members and fragmented at 28.

Root cause: every node called `join_peers` with all known members every ~6 s.
iroh-gossip (HyParView) keeps a small bounded active view, so at 28 members the
constant full-set joins evicted each other's neighbours and the relay overlay
never stabilized. The all-to-all repair that fixes a 3-node star is poison at
fleet scale.

Fixed: `presence_rejoins` now targets only peers not heard within the online TTL,
sampled at random and capped at `PRESENCE_REJOIN_SAMPLE = 3` per share per tick.
Once every known member is heard, no rejoins are issued and gossip's own shuffle
maintains the overlay; a partition is repaired by the partitioned side, which sees
the low online count. Selection is the unit-tested pure `select_rejoin_targets`.
Membership held 28/28 in soaks #6–#8.

## 8. OutOfSync doc-resync storm saturated fleet CPU (O(N²) sessions)

After the #7 mesh fix, the mesh held while idle then collapsed to ~7/28 within a
minute of churn; daemon CPU climbed to 300–1400 % per node, reconcile passes took
69 s on a 0.47 GB corpus, and IPC timed out fleet-wide. Logs showed 1200+
"re-kicked doc sync" lines in 17 min. While a share read `OutOfSync`, every member
issued a `doc.start_sync` kick every ~6 s against all ~27 known members; set
reconciliation runs on both ends, so a mostly-diverged fleet ran O(N²) concurrent
sessions continuously. The CPU load then delayed presence beats past the online
TTL, collapsing the roster — the same "repair everything, all the time" pattern as
#7, one layer up.

Fixed with bounded repair: at most one kick per share per
`DIVERGENCE_RESYNC_KICK_SECS` (30 s), each against at most `DOC_RESYNC_SAMPLE = 3`
randomly-sampled members (pairwise reconciliation means any one up-to-date peer
heals us). Live doc sync keeps replicating between kicks.

## 9. Unbounded path-open retry queue in iroh core → OOM abort at fleet scale

In fleet soaks #3–#4 daemons died with `memory allocation of N bytes failed`, N
doubling (5, 10, 20, 40, 80 GiB). RSS grew 15–40 MB/s on nodes with
partially-synced, churning peer sets; growth continued through a share pause while
blob data on disk barely moved, and deaths cascaded.

Root cause (allocation backtrace via a tracing allocator): the growth is
`VecDeque::push_back` in iroh's per-remote path-open retry queue
(`remote_state.rs`). When `open_path_ensure` fails with
`RemoteCidsExhausted`/`MaxPathIdReached`, the address is pushed to
`pending_open_paths` without dedup and a drain 333 ms later re-opens each entry on
all connections, re-pushing every one that still fails. A remote whose CIDs stay
exhausted — a dead or overloaded peer, of which a struggling fleet has plenty —
turns the queue into unbounded growth until the deque's doubling realloc fails.

Fixed through 0.9.x with a vendored iroh patch (`vendor/iroh`, one hunk): dedup
`pending_open_paths` on push and cap it at 64 entries. From 0.10.0 the fix is
upstream's, in iroh 1.4.0 and later: an address is queued once, with no cap. That
version has not been through a fleet soak here. Kept as defense-in-depth:
the iroh-blobs provider accept loop is capped at 16 concurrent streams per
connection, and swarm part-primaries rotate only over members that can serve a
range.

**Upstream (2026-07-24).** Independently reported by another operator as
[iroh#4390](https://github.com/n0-computer/iroh/issues/4390) — same code path,
same backtrace, a single ~24 GB allocation measured on macOS. It was open through
iroh 1.3 and closed on 2026-10-06, fixed in 1.4.0. Their report adds two things we did not
know:

- The multiplier is the **connection count**. The drain calls
  `open_path_on_all_conns`, so draining one address with C connections at the cap
  re-queues it C times. With a single connection it is steady-state — this only
  manifests at **≥ 2 connections** to the same peer, which is why it took fleet
  scale to surface.
- It was **introduced in 1.0.0** by [iroh#4296](https://github.com/n0-computer/iroh/pull/4296),
  which wired `MaxPathIdReached` into a requeue branch that previously handled
  only `RemoteCidsExhausted`. The trigger is peers advertising addresses the host
  cannot route to (NAT-mapped IPv6, overlay-network addresses).

Our patch was re-shaped to match the fix proposed in that issue (a dedup + cap
helper) so the hunk drops out cleanly when upstream merges. **Not addressed by
either patch:** the issue's closing note that persistent `MaxPathIdReached`
implies unreachable candidate paths are never abandoned to free path-id budget.
Dedup+cap bounds the memory; that path-lifecycle question is still open upstream
and remains a plausible source of wasted path-open churn for us.

## 10. Multi-master delete raced a peer's still-pending initial publish

In fleet soak #7, files deleted by churn on one master while another master was
still importing/publishing the same seeded corpus came back fleet-wide: the slower
master reached the path, saw file-on-disk with no live replica entry (a tombstone
reads as absence, indistinguishable from never-seen), classified it as new local
content and re-published it. Steady-state deletes propagate correctly; only the
concurrent-independent-seeding window was racy. Deletion-as-absence cannot tell
"deleted" from "not yet seen", and the engine deliberately biases toward not
destroying content it can't prove was deleted.

Fixed with timestamped tombstones: a delete also writes a `\x00t/<path>` control
entry carrying the delete time and the deleted content's hash. `read_remote_files`
resolves tombstones against live content by LWW (order-insensitive; ties favour
content), and the merge's "new local file" arm suppresses a local file only when
it is the exact deleted content still lingering (same hash and not-newer mtime) —
different content at that name is a genuine re-add and always publishes. This also
fixed the "vanishing ISO": a file copied or extracted keeps its source's older
mtime, so the earlier mtime-only rule deleted every replace-after-delete forever.
Legacy tombstones (no hash) fall back to the time-only rule. Covered by
`tombstone_suppresses`, `delete_survives_unseen_master_copy`, and
`replaced_file_survives_stale_mtime`.

**Reopened and re-fixed (2026-07-24): the tombstone fix had a hole.** The
suppression above only works if the joining master has *already received* the
tombstone — `tombstones.get(&path)` must be populated. Nothing enforced that
ordering. A master that reconciled before its initial doc sync landed saw an
empty `tombstones` map, fell through to the "brand-new local file" arm, and
published its copy. Because that publish carries a record timestamp NEWER than
the delete, `resolve_tombstones` then awarded the path to the content and
**dropped the tombstone permanently** — the delete was undone on every member,
with no later pass able to repair it (the tombstone no longer exists to win).

This surfaced as an intermittent `delete_survives_unseen_master_copy` failure
that only appeared under load (a busy box makes the reconcile beat the sync).
It read like a hang; instrumentation showed the opposite — 451 reconcile passes
in 120 s with zero errors and healthy sync of the *other* file, converged stably
on the resurrected one. Not a flaky test: a real, silent, data-loss-adjacent
bug. In production the trigger is ordinary — a laptop that was offline, or a
device re-seeded from a backup, rejoins holding old copies and undoes deletes
fleet-wide.

Fixed by extending the `replica_seen` gate — which already guarded the
ignore-list and member-registry publishes for exactly this "a virgin replica
can't tell deleted from unsynced" reason — to the **file content publish** in
the merge's new-local-file arm. `replica_seen` is now computed before the merge
(it only needs the doc reads, all of which precede it) and a share we minted
ourselves stays exempt, since its replica is authoritatively empty. A deferred
file goes onto `still_skipped`, so it can't mark the folder settled and is
retried next pass: publication of genuinely new content is delayed by a pass or
two, never dropped. Regression test: `tests/tombstone_race.rs`, which uses
`add_share_open` to reconcile a joining master provably blind (replica opened,
live-sync not yet started), making the race deterministic instead of
load-dependent.

## 11. iroh-docs `del` is prefix deletion — prefix-nested filenames collide

iroh-docs 0.101's `Doc::del` deletes entries matching the author and key *prefix*,
so `del("foo.txt")` also clears `foo.txt.bak` (same author) existing at that
moment. Deleting a file whose name is a strict prefix of another's (`report` vs
`report-final`) transiently clears the longer path's entries too; viewers delete
the longer file and the master re-publishes it on its next scan, so it self-heals
with a newer record — a transient viewer-side deletion, not permanent loss. Latent,
rare, found during the #10 fix. The #10 tombstone fix deliberately avoids new
hazards here: republishes do not `del` stale `\x00t/` markers (they lose LWW
instead), because `del("\x00t/foo")` would nuke the live tombstone of a deleted
`foobar`. A real fix needs upstream exact-key delete, or prefix-free app keys (a
wire-format change).

## 12. LWW compares local file mtime against the doc record timestamp

The merge compares the local file's content mtime against the doc *record*
timestamp (`re.ts`, when the record was written) — two different clocks. A delayed
publish yields a high `re.ts` for older content, and the comparison is subject to
wall-clock skew between masters; ties favour local. Soak evidence (fleet #7): under
heavy initial-sync load, a write on master A followed 1.2 s later by a write on
master B resolved fleet-wide to A's older content, because A's record got its
timestamp at publish, after B's file mtime. The fleet stayed fully consistent; the
ordering just didn't match wall-clock intent. Wall-clock ordering across masters is
only honoured when edits are spaced further apart than publish lag; causal ordering
(edits made after seeing the other side) is always honoured, and the soak harness
asserts the causal form. Largely inherent to multi-master LWW; a deliberate design
note, no behaviour change proposed.

## 13. Master-side in-place corruption propagates instead of healing

On a master, content that differs from what it published — even same-size,
same-mtime in-place corruption that a deep verify surfaces — is indistinguishable
from a legitimate edit, so it gets published to peers rather than healed. Only
viewers heal from the manifest. This is fundamental to "master = source of truth",
but on a multi-master share it means one corrupted master can overwrite good copies
on the others (LWW decides). Inherent, not a clean bug, so the disposition stays a
design note — but the silent part is now addressed: a master emits a WARN before
republishing content whose hash changed under a *forced* deep verify while the
folder's (path, size, mtime) signature held steady (`is_silent_corruption_scan`
gates it, so a normal edit — which moves the signature — stays quiet). The publish
still happens (a master is the source of truth); it is no longer silent. The gate
logic is unit-tested by `silent_corruption_scan_only_on_forced_verify_with_steady_signature`.

## 14. Replicated ignore-list content never reaches peers (silent fallback)

The `\x00ignore` entry stores its CBOR list as blob *content* (`set_bytes`), but
every replica disables iroh-docs' content auto-downloader (so file blobs are
fetched engine-driven, peers-first) and nothing else fetches the ignore blob. On a
peer the entry's metadata syncs but `blobs.has(hash)` stays false forever, so
`read_ignore_list` returns `None` and the reconcile silently falls back to the
locally-configured list. A viewer with local copies of paths a master ignores can
therefore delete them (the mirror treats not-in-replica as deleted). The fallback
is silent and the common case (no custom ignores, or identical lists) behaves the
same, which is why it survived. Found while designing the `\x00m/` member
registry, which dodged the same trap by encoding its payload in the doc key (see
`member-registry.md`).

Fixed by riding the key the same way: the list is now encoded into a `\x00i/` +
CBOR doc key (`ignore_list_key`/`decode_ignore_list`) with a marker value, so it
syncs as doc metadata and reaches every peer with no blob fetch. `read_ignore_list`
reads the `\x00i/` prefix and takes the freshest entry by record timestamp
(last-writer-wins across masters). The legacy `\x00ignore` value-blob entry is
ignored and harmlessly orphaned; old readers skip the unknown control key
(wire-compatible). Covered by `ignore_list_key_roundtrips_and_rejects_foreign_keys`
(unit) and `viewer_honors_replicated_ignore_list` (loopback, `--ignored`).

## 15. Doc writes during a virgin replica's initial sync can churn the session

A local doc write while a share's *initial* doc-sync is still in flight can
churn/restart the sync session. If a joining master's first merge then runs against
a still-virgin replica, it republishes its local copies as brand-new entries whose
fresh LWW timestamps beat existing delete tombstones — re-opening the #10
resurrection race from the other side. Reproduced deterministically while building
the member registry (2026-07-10): publishing a member record early in a joining
co-master's first pass flipped `delete_survives_unseen_master_copy` from ~10 s
green to a reproducible 120 s timeout. Fixed for member records by publishing only
at the end of a pass gated on `replica_seen`. The remaining exposure — a joining
master whose configured ignore list differed from the replicated one published
`\x00ignore` at step 1 of its first pass — is now closed the same way: the
key-encoded ignore publish (see #14) is deferred to the end of the pass and gated
on `replica_seen || we_minted`. A joining master waits for its initial sync; a
fresh creator (authoritative empty replica, nothing to sync from) still bootstraps
its list on pass 1, and that first `\x00i/` entry is what flips `replica_seen` true
thereafter. Guarded against regression by `delete_survives_unseen_master_copy`.

## 16. Cold-join bootstrap was a single creator endpoint id

Reproduced and fixed live on a 5-member pool (2026-07-14). A device added from a
share key never synced: it showed exactly one other member (nameless, "Viewer",
offline, 0 %) while the share itself reported `Healthy 100%` (see #17), its replica
stayed at `seqno=0`, and its folder stayed empty — with a clean daemon log.

Root cause: a share added without an explicit bootstrap had a bootstrap set of one
entry — the *creating* device's endpoint id, stamped into the key at mint time. If
that device was offline, a joiner had nowhere to dial, and every mechanism that
knows multiple peers is downstream of first contact and never engaged. So the
design intent — any master key holder can bootstrap a joiner — was not implemented.
The lone ghost member was the failed bootstrap itself, noted as a peer because
`SyncFinished` fires on failed syncs too.

Fixed in two layers. First, remembered members join the dial set: `peer_names` had
persisted every member's endpoint id all along but was only ever used to *label*
the roster; those rows now seed `open_share`'s bootstrap and feed presence rejoin,
doc resync, and content self-heal — making every restart resilient to any single
member being down. That doesn't rescue a first-ever join (nothing remembered yet),
which is the second layer: a rendezvous derived from the share key
(`rendezvous.rs`). Every master periodically publishes its `EndpointAddr` as a
[pkarr] signed packet named by the share's public key and signed with the share
seed. Any key holder resolves that name with nothing but the key it already has;
viewers can resolve (needs only `master_pub`) but cannot publish or forge (signing
needs `master_seed`). All masters publish under one name, so the record is
last-writer-wins — self-healing, since a down master stops republishing and the
newest packet is by construction from one alive within the last `REPUBLISH_SECS`
(120 s). Lookups happen only while a share can reach nobody, so a healthy pool never
contacts the pkarr server. The rendezvous only helps once the masters run this code,
so update masters first. Test:
`joiner_with_a_dead_creator_still_syncs_via_rendezvous`
(`crates/seed-core/tests/rendezvous.rs`, `--ignored`).

[pkarr]: https://pkarr.org

## 17. A fully-partitioned node reports `Healthy 100%` (health of an empty set)

Every peer comparison the engine makes filters on *online* peers — the health
percent, `converged_with_online_peers`, the consensus fingerprint — and all are
vacuously true of an empty set. A node that reached no masters agreed with everyone
it could hear (nobody) and held everything it knew about (nothing), reporting
`Healthy 100%` — 100 % of nothing. This is what let #16 sit undetected on a live
share for over a week.

Fixed (2026-07-14): an empty comparison set is ignorance, not health. A new
`ShareStatus::NoPeers` is reported whenever a share can reach no member, ranked
above `OutOfSync` (which is sticky). The subtlety is that two states have zero
reachable peers and only one is a fault: a share this device *created* that nobody
has joined yet is genuinely alone and stays `Healthy` — so `isolated()` is
`online == 0 && (known > 0 || !we_minted)`. `health_alerts` no longer treats "no
online peers" as `Offline` (which paused the episode clock); an isolated share is
`OnlineDegraded` and escalates on the normal 12 h track. Surfaced in the GUI label,
the tray tooltip, the Android status dot, and the soak anomaly detector. Test:
`crates/seed-core/tests/isolation.rs` (`--ignored`).

## 18. A locked OS keystore silently demoted a master to viewer, reverting edits

Reproduced in the field then synthetically (2026-07-14). Master shares keep their
seed in the OS keystore; on startup `reload_shares` loaded it to restore write
capability, and if the read failed it logged a WARN and carried on with the stored
seedless key — which is by definition a *viewer* key. The trigger is a plain
startup race: the `systemd --user` daemon starts at boot before the login keyring
is unlocked, the unlock prompt is dismissed, and the share runs read-only for the
rest of the process's life. This was data loss, not graceful degradation: a viewer
treats the replica as authoritative and reverts local edits via `self_heal_file`,
which fetches the old bytes from a peer and writes them over the local file. So a
user editing files in what they believed was their own master share had those edits
pulled back down and destroyed, while every screen read `Healthy`. The write path
was already defended against this keystore flakiness; the read path had neither a
bound nor a fallback.

Fixed: a master that cannot load its write key is held **inert** — not opened,
never reconciled, so it cannot touch the user's files (read-only is not a safe
fallback for a master). The fault is visible via `ShareStatus::KeyLocked` ("Write
key locked — unlock your login keyring", naming the cure) in the GUI, CLI, and
Android, and the share stays listed. It recovers in place: `retry_inert_shares` (then `retry_locked_keys`)
re-asks the keystore every `KEY_RETRY_SECS` and opens the share the moment the key
is available, no restart. The read is now bounded (`load_seed_bounded`,
`spawn_blocking` + 5 s timeout) like the write path. The data-loss test needs a live
peer — the revert works by fetching from one, so a one-node test passes against the
buggy code and proves nothing (`crates/seed-core/tests/keystore.rs`, `--ignored`).

## 19. A just-joined member's empty replica trips false `OutOfSync`

Reproduced in the field (2026-07-15), then pinned by unit test. Add a new member
and, within the settle window (`DIVERGENCE_SETTLE_SECS`, 45 s), the share flips to
`OutOfSync` — "members disagree" — long before the newcomer has downloaded
anything. This is #17 turned inside-out: the health of an empty *manifest* rather
than an empty peer set. A freshly-added member hasn't synced the replica, so its
merged manifest is empty, which reports `health == 100` (100 % of nothing) and a
perfectly valid nonzero `manifest_fingerprint` (`FP_EMPTY`). Divergence detection
compares against members that are settled (`percent >= 100 && manifest_fp != 0`)
precisely to exclude ones that are merely behind — and the virgin newcomer passed
both filters, so every established peer read it as a fully-synced member holding a
different fileset.

Fixed with two guards keyed on `replica_seen`: `advertised_fp` broadcasts the
documented `0` = "unknown" sentinel while virgin (which the settled/online filters
already exclude), so a just-joined node counts as behind, not diverged; and
`self_settled` now also requires `state.manifest_fp != 0`, since you cannot claim a
peer disagrees with a fileset you have not synced yet. An empty but *established*
share is unaffected (its master has written an ignore entry or member record, so
`replica_seen` is true). Tests: `advertised_fp_is_zero_until_replica_seen`,
`divergence_ignores_a_virgin_peer_reporting_full_health`.

## 20. In-place file overwrite re-downloaded the blob twice

User-reported. A master overwrote an existing file with new content (same name, no
delete). A peer downloaded the new blob to ~99 %, then created `<name>.seedheal-tmp`
and downloaded the entire blob again over the network before replacing the on-disk
file. `materialize` fetches the blob into the local store then exports it to the
target, but that export was gated on `if !target.exists()`; for an in-place
overwrite the old file is still on disk, so the export was skipped and execution
fell through to `self_heal_file`, which re-streams the whole blob — pure waste,
since the store already had verified bytes.

Fixed: when the blob is complete in the store but the target holds stale content,
remove the stale target and export from the store (zero-network); `self_heal_file`
is now only the last resort. Related hardening: the staging file used
`with_extension`, which *replaces* the extension, so `a.bin` and `a.txt` both staged
through `a.seedheal-tmp`; `heal_tmp_path` now appends the suffix to the full name.
Tests: `inplace_overwrite_large_file_converges`, `heal_tmp_path_appends_and_is_unique`.

## 21. Large downloads never resume after suspend/resume

User-reported, field-verified fixed in v0.6.9. On a laptop that suspends
frequently, a large file (e.g. a 1.8 GB ISO) stuck mid-sync at some percent and
never finished, while small files synced fine and always-on desktops shared the
same file instantly. The node often appeared to upload while stalled on download,
and only a daemon restart cured it.

Root cause: on an `s2idle` resume the OS tears down QUIC sockets, the relay
connection, and gossip neighbours, but iroh's `netwatch` does not fire a
network-change event for that resume — so the endpoint wakes believing dead
connections are live and never re-establishes. A large transfer can't finish inside
one short wake window; small files finish in a single window, so they look fine.

Fixed: `Engine::on_resume()` calls `iroh::Endpoint::network_change()` (rebind
socket + re-home relay, bounded), unconditionally rebuilds every active share's
gossip presence subscription, and returns a `DocResync` per share to re-kick doc
live-sync — the in-process equivalent of the restart that used to be the only cure.
It is triggered by a `seed-daemon` listener on logind's `PrepareForSleep` signal
(Linux only; best-effort). `Node::shutdown()` now also flushes a partial download's
verified-range bitfield to disk before router teardown so a restart mid-download
resumes from disk. Field-verified 2026-07-21: a 1.8 GB ISO completed across three
real suspend/resume cycles with no restart. Tests:
`crates/seed-core/tests/resume.rs` (`--ignored`).

Windows and macOS are now wired too. Rather than the native power events
(`WM_POWERBROADCAST` / `NSWorkspace`), which need a message pump / run loop the
daemon has in neither its console nor its Windows-service mode, non-Linux platforms
run a dependency-free **wall-clock-gap watchdog** (`sleep_monitor_loop`,
`#[cfg(not(target_os = "linux"))]`): a suspend freezes the monotonic sleep timer
while wall time keeps advancing, so a wall gap far larger than the ~20 s tick means
the machine just resumed. Both it and the Linux logind path call the shared
`drive_resume` → `Engine::on_resume`. A spurious trigger from a forward clock jump
is harmless (`on_resume` is idempotent); detection latency is at most one tick. The
native OS hooks remain a possible future refinement if immediate, jitter-proof
detection is ever needed. Power-event behaviour is validated by real suspend on
each platform (the watchdog branch also compiles as the Windows build's active
path).

## 22. Blob store never garbage-collects (unbounded growth)

Found 2026-07-21 during cleanup. Disk-only; no correctness impact. GC primitives
exist in `vendor/iroh-blobs/src/store/gc.rs` (`gc_run_once`, `run_gc`, `GcConfig`)
but were never invoked from `seed-core`/`seed-daemon`. Orphaned blobs — most
visibly incomplete partials left over from a removed share — sat on disk
indefinitely (observed: two stranded partials totalling ~2.5 GB from a deleted
share). Complete blobs are reference-exported (`ExportMode::TryReference`) into the
share folder rather than duplicated, so the reclaimable garbage is mainly stranded
partials and outboards.

Fixed: the blob store now runs GC with an hourly sweep (`GC_INTERVAL_SECS`), wired
via `FsStore::load_with_opts` in `node.rs`. The sweep's protected ("live") set is
recomputed from **the live replicas** — `Engine::gc_refresh_job` (built under a
brief lock, run off-lock every ~2 min from the daemon's periodic loop) enumerates
`Query::all()` over every share's doc and unions **every** entry's content hash
(all keys and versions, including the tiny marker-value blob that control keys
`\x00m/`/`\x00i/`/`\x00e/`/`\x00t/` point at), plus in-flight download targets. The
set is published to a shared `GcProtect` whose store-side `add_protected` callback
copies it in synchronously (no `await`, so it meets the callback's `Send + Sync`
bound). Completeness is handled by construction (all entries, not the `sync_index`
cache) and fail-closed: no set published, or any replica read error, aborts the
sweep rather than deleting against an unknown set. Even so the sweep only ever
touches the blob *store*, never a synced folder, so a stale set at worst costs a
blob re-import/re-download. Removing a share drops its doc from the next refresh, so
its orphaned blobs become reclaimable. Test: `crates/seed-core/tests/gc.rs`
(`--ignored`) proves the live set covers a share's content and empties when the
share is removed.

## 23. Fleet-wide silent isolation (phantom liveness + dead presence overlay)

User-reported (field). Files stopped propagating fleet-wide and every member
flapped `Syncing ⇄ all offline`, not recovering until a manual `relay-remove` or a
service restart. Root-caused to a custom relay that answered its own handshake/ping
while forwarding no client↔client traffic, so `is_connected()` stayed `true` and
nothing self-healed. This is the machinery the resume fix (#21) extends via
`Engine::on_resume`.

Two independent failure modes. First, phantom liveness: the doc-event task
refreshed a peer's `last_seen` on every `SyncFinished`, including *failed* syncs, so
a partitioned node marked every peer online on each retry and reported a vacuous
`Healthy 100%` instead of the honest `NoPeers` — so the isolation ladder never
engaged. Second, a dead presence overlay while transport is alive: after a partition
doc-sync often recovers (a successful `SyncFinished` marks peers online) while the
gossip presence overlay stays silently dead (peers stick at `seqno=0`, the member
list flaps on the TTL), and because doc-sync keeps the share non-isolated the
total-isolation ladder never engaged.

Fixed: liveness is honest — `note_sync_finished` refreshes `last_seen`/`last_contact`
only when the sync actually succeeded, restoring real `NoPeers` status
(`failed_sync_never_marks_a_peer_online`). `isolation_recoveries` is generalized to
`connectivity_recoveries` with two ladders: ladder 1 (total isolation, forces
public-relay fallback) and ladder 2 (presence overlay dead while transport is alive)
which rebuilds the gossip presence subscription in-process. Presence liveness is now
tracked separately from transport (`last_presence` vs `last_contact`).

## 24. Empty directories are not mirrored

The manifest tracks files only, so an empty directory is never materialized on a
peer: deleting a folder's last file leaves the empty dir on the master while the
viewer never creates it. Benign — a recursive diff flags it — and distinct from
empty *files*, which do sync (they ride the signed manifest; see the empty-file
handling around `\x00e/`). Design note, no change planned.

## 25. Cross-volume viewer dedup left a 2× copy on Windows

Fixed via the vendored iroh-blobs patch. When a viewer's mirror folder is on a
different volume than its data dir, `ExportMode::TryReference` does a
`std::fs::rename(source→target)` and only falls back to copy on `EXDEV` (18, Linux).
Windows returns `ERROR_NOT_SAME_DEVICE` (17), which upstream iroh-blobs doesn't
match, so the export failed outright, the file was materialized by self-heal, and
the auto-downloaded owned blob was never converted to a reference — so it lingered
as a full second copy (measured 100.91 MB vs 0.91 MB same-volume for a 100 MB file).
The vendored patch (`vendor/iroh-blobs`, `[patch.crates-io]`) treats err 17 as a
cross-volume move and falls back to copy + `External`; a reclaim retry queue in
`engine.rs`/`node.rs` then deletes the leftover owned copy once Windows releases the
handle (~3 s). The patch is inert on Linux, which gets `EXDEV` and was never
affected.

## 26. Settings IPC is a stub the GUI never calls

`IpcRequest::GetSettings`/`SetSettings` and `Settings { use_relays,
custom_relay_url }` are defined in `seed-ipc`, but the daemon handlers return
defaults and no preferences window exists (the gear popover has a fixed set of
actions). Dead wire surface for now. Deferred — it becomes the natural home for a
notification opt-out toggle and similar per-device settings later.

## 27. Presence is unsigned — name/health/fingerprint spoofable by members

Presence payloads (`crates/seed-core/src/presence.rs`) are unsigned, so any share
member can broadcast presence claiming another member's identity, name, health, or
manifest fingerprint. File *content* stays safe — the manifest is signed by the
namespace key — but a member can forge "healthy" or trigger a false unhealthy alert
on masters. Accepted risk for v1: members are trusted in the intended deployment. A
signing pass over presence is tracked as deferred work.

## 28. Full stat-walk per share every reconcile tick

`scan::quick_signature` runs from every reconcile tick (750 ms) and stat-walks the
entire share tree. At thousands of files — and especially the ~28 daemons sharing
one disk in the fleet soak — this is measurable sustained CPU/IO. Design note: if it
proves significant, add adaptive backoff (stretch the scan interval while the
signature is stable, snap back on doc events).

## 29. Swarm deadline is fixed regardless of blob size

`SWARM_DEADLINE_SECS = 300` gives a single swarmed-blob attempt five minutes, so a
6 GB ISO needs ~20 MB/s sustained per attempt. Retries resume via chunk ranges, so
slower links still make progress across attempts, but with deadline-retry noise in
the logs and status. Design note: if deadline retries recur on LAN-class links,
scale the deadline with blob size.

## 30. A file written *during* a reconcile pass stops propagating

User-reported, field-diagnosed on the live system. A 1.88 GB ISO was copied over an
existing file in a share. It did not reach the other members. Every member reported
`Healthy 100%` throughout, and the peers' fingerprints agreed — the fleet was
confidently, consistently wrong.

**Field evidence** (master `bigDev`, share `ef455b63…`, ~3 h after the overwrite):

```
$ seed-cli peers --share ef455b63…
This device  name=bigDev     Master  online=true  100%
0f4b6c4987b481a4  name=steebP14s  Master  online=true  100%  path=direct
1f4137766c083f76  name=lilDev     Viewer  online=true  100%  path=direct

$ cargo run -p seed-core --example showindex -- state.db ef455b63… WinRx
WinRx_11_25H2.iso
  base=52f91659…  DIFFERS  disk=63c6426c…
```

Every member online over a *direct* path, every member at 100%, and the master's own
base index disagreeing with its own disk. The blob store had no entry for
`63c6426c…` at all — newest content blob predated the overwrite by two days — so the
new bytes were never imported, let alone published. Nothing was broken about
connectivity; the engine had simply stopped looking at the file.

The two diagnostics used are kept as examples: `examples/hashfile.rs` (what hash
would we publish for this file) and `examples/showindex.rs` (what does the persisted
base index say, and does it still match disk).

**Mechanism.** A reconcile pass ends by re-walking the folder and recording that walk
as the share's "settled" `quick_signature`:

```rust
let new_quick_sig = scan::quick_signature(&self.folder, &ignore_set, &skipped_set);
```

The intent was right — the pass writes files itself (materialize, revert, delete),
and re-scanning our own writes on the next tick is pure churn. But the walk cannot
tell our writes from anyone else's. A pass on this share takes **80 seconds**
(measured: the 4-hourly deep-verify passes log `pass took 79s`…`85s`), and copying
a ~1.9 GB file onto a spinning disk takes minutes. So the user's write lands inside
the pass, and the end-of-pass walk absorbs the new `(size, mtime)` into the baseline
**without the pass ever having hashed the new content**.

The next tick then computes `quick_sig == last_quick_sig`, sets `do_scan = false`,
and builds its local view from the *base index* — the old hash. Local and remote
agree on the old hash, so there is nothing to do. Forever. The master is blind to a
file sitting in plain sight on its own disk.

Nothing recovers it except an unrelated edit moving the signature, or the periodic
deep verify — `DEEP_VERIFY_INTERVAL_SECS = 4 * 3600`. **Worst-case propagation delay
for an overwritten file was four hours**, and the field log shows exactly that
signature: between restarts, the only reconcile passes long enough to be logged are
the ones the 4-hourly deep verify forced.

**Why every member still said `Healthy 100%`.** Two independent reasons, both of
which had to be fixed:

* The **master** was not lying by its own lights — it genuinely believed the old
  hash was current, so its manifest, its fingerprint and its health were
  self-consistent. Health could not catch this.
* **Health never consulted the filesystem.** It scored the merged manifest against
  `blobs.has(hash)` — the *blob store*. A member that has fetched the content but
  failed to write it to disk (locked target, failed export, a self-heal that never
  completed) therefore reported a full 100% over a stale file. That is a second,
  independent way for `Healthy 100%` to sit on top of wrong bytes, and it is what
  would have hidden the receiving half of this report.

**Fix.**

1. `scan::signature_map` now returns the per-path `(size, mtime)` the walk saw, and
   `scan::settled_signature(before, after, wrote)` computes the settled value from
   only what the pass can vouch for: paths **we** wrote (absorbed — that is the
   churn the signature exists to prevent) and paths whose metadata is unchanged
   since the pass's opening walk. Anything else drifted under us: it is excluded and
   the result is domain-separated with a drift tag, so the next pass's plain walk
   *cannot* compare equal and the full scan is forced. Mid-pass deletes need the tag
   rather than exclusion — there is no surviving path to exclude, and without it the
   next walk agrees and the delete never propagates. The reconcile tracks `wrote`
   across every disk-mutating branch of the merge.
2. Health is now a claim about the **mirrored folder**, not the blob store: a path
   scores full credit only when the post-pass index says the file on disk carries
   the manifest's hash *and* the blob is complete. Otherwise it scores its fetched
   bytes, capped strictly below full — an unwritten file can no longer reach 100%.
   Paths we published or tombstoned this pass are excluded from the comparison,
   since the pass-start remote view is stale for exactly those.

**Tests.** `crates/seed-core/tests/live_folder.rs` — a suite for writes that land
*during* a pass, delivered deterministically through the new
`ReconcileJob::debug_before_settle` seam rather than by racing a background writer:
mid-pass overwrite (different size and same size), create, delete, a file rewritten
across four consecutive passes, and the co-master path. Each also asserts
`assert_healthy_nodes_agree` — any two nodes claiming 100% on the same manifest must
hold byte-identical folders. Unit coverage of the settle rule itself is in
`scan.rs` (`settled_signature_*`).

**Open sub-question: the deep verify did not rescue it either.** The 4-hourly
`periodic_deep_verify` is the designed safety net for exactly this state — it sets
`force_deep_verify`, which makes the next pass scan regardless of the signature, and
a forced scan of a file whose disk hash differs from its base *must* reach the
"remote untouched, local changed → publish local" branch. The log shows one firing
at 19:30:43 UTC, 11 minutes after the overwrite, and the pass completing in 83 s —
but no import happened (no new blob, base unchanged), and 83 s is exactly the
duration of every other deep-verify pass on this share going back days, i.e. the
duration of a pass that finds nothing to do. Either the force wasn't applied to the
pass that ran, or the forced pass didn't scan. **Not explained.** The fix above
addresses the cause of the stuck state, not this failure of the net beneath it;
`ShareState::full_scans` (`debug_full_scans`) is the counter to instrument next, and
it is not currently reachable over IPC. Worth resolving before relying on the deep
verify as a backstop for anything else.

**No user-facing recovery existed.** `Engine::publish` — behind the GUI's Publish
button and `seed-cli publish` — is just `reconcile`, which honours the signature
gate. So the one control a user would reach for when a file isn't syncing could not
fix this state. The workaround, before the fix, is to change *anything* else in the
folder: that moves the signature and forces the full scan.

**Note on test coverage.** The pre-existing `inplace_overwrite_large_file_converges`
covers overwrite-*between*-passes and passed throughout; the whole class of
mid-pass mutation was untested. Every integration test in `seed-core` is also
`#[ignore]`d and so does not run under a plain `cargo test --workspace` — see
`docs/testing.md`.

## 31. The OS keystore is per-user, but the share DB is machine-wide

On Windows the daemon ships as a service running as **LocalSystem**
(`SeedSyncDaemon`), while the GUI runs as the logged-in user. `default_data_dir`
deliberately returns the *machine-wide* `%PROGRAMDATA%\SeedSync` for exactly that
reason — the comment on it reasons explicitly about "the service↔user account
boundary" so both sides derive the same socket and read the same `state.db`.

The **keystore has the same boundary and no equivalent handling.** Windows
Credential Manager is per-user, so `secrets::store_seed` writes into whichever
account's store the writing process happens to be running as. A share created
while running the daemon in console/dev mode (as the logged-in user) stores its
seed in *that* user's credential store; the LocalSystem service then reads the
same machine-wide `state.db`, sees `seed_in_keyring = 1`, finds no credential,
and correctly refuses to act — landing in #18's "held inert" path. The reverse
happens too: a share created by the service is invisible to a console-mode
daemon.

Harmless in normal operation, because the GUI is only an IPC client and never
opens the engine itself — only the daemon needs the seed, and a given install
runs it one way. It bites when switching between dev and service mode on one box.
The same applies to a Linux `systemd --system` unit vs a `--user` one.

Found while auditing #32: the production DB held one master share with
`seed_in_keyring = 1`, yet the logged-in user's credential store contained no
entry for it — the seed was in LocalSystem's store all along.

No fix attempted. Options if this ever bites for real: key the credential by
account, store the seed in the machine-wide DB encrypted with a DPAPI *machine*
key, or refuse to open a share whose seed was written by a different account with
an explicit error instead of the generic inert state.

## 32. A full OS credential store silently downgrades a master seed to plaintext

`persist_share` stores a master's seed in the OS keystore and, on failure, falls
back to writing the **full master key into `state.db`** (`key.encode()` rather
than `key.encode_viewer()`, `seed_in_keyring = 0`) behind a single
`tracing::warn!`. The share keeps working, so nothing surfaces to the user: a
secret that was meant to live in the OS keystore is now sitting in a plaintext
SQLite row, announced only in a log line nobody reads.

The trigger is not hypothetical. Windows Credential Manager caps credentials per
logon session (~512) and then fails `CredWrite` with `ERROR_NOT_ENOUGH_MEMORY`
(8) — which is what happened on the maintainer box (see below), and which *any*
application filling the store can cause. macOS Keychain and Secret Service have
their own failure and denial modes.

**How it surfaced.** The `keystore` suite began failing mid-session with
`OS keystore unavailable; storing key in DB instead: Windows error code 8`. Error
8 was initially dismissed as environmental. It was not: the integration tests had
leaked **639** `seed-sync` credentials into the user's store, because creating a
master share writes a seed but only `Engine::remove_share` deletes one, and tests
tear down with `shutdown()`. Roughly 34 leak per full acceptance run, so the box
crossed the cap and every subsequent master share silently took the plaintext
fallback. Clearing the stale entries made the suite pass again, confirming the
mechanism. Test-side fix: `common::SecretGuard`, a `Drop` guard (panic-safe,
because red runs are exactly when tests leak) bound at every share-creating site,
plus a guard field on `Cluster`.

The *product* behaviour is unchanged and still a design note: the fallback is
deliberate — losing the keystore should not brick a master — but the silent
downgrade in secrecy deserves at least a visible, non-dismissable status rather
than a WARN, in the spirit of #18's "the fault must be visible and name itself".

## 33. The hourly GC sweep deletes live content blobs; the fleet loses the ability to serve them

**Open (fix written, verification soak running).** Pre-existing — reproduces
identically on 0.6.10 and 0.7.0. Files on disk are never harmed, but the fleet can
be left holding content **no member is able to serve**, and the status line stops
meaning anything an hour after start.

### What actually happens

Two independent faults share one symptom, which is why reading the samples alone
misled this investigation twice.

**`Syncing 99%` — not a byte shortfall at all.** `list_summaries` caps a node at a
hardcoded 99 when `s.health >= 100` but any online peer advertises a different
manifest fingerprint. The node holds every byte; it just has not heard agreement
yet. Normally transient, and it logs no shortfall because none exists.

**`Syncing 98%` — real content loss from the blob store.** `GcProtect` publishes a
protected set recomputed from the replicas every ~120 s (`presence_loop`, every
40th 3 s tick). The store's GC sweep runs on its **own** hourly timer and does not
wait for it. Any blob imported or downloaded inside that window is referenced by
the replica but absent from the snapshot the sweep reads — so the sweep deletes it.
Churn at ~10 paths/minute puts ~20 paths in every 120 s window; the soak lost 18.

```
14:41:12.431  gc: start externally_protected=1054
14:41:12.440  deleted 213 blobs
14:41:12.608  health 99% - 20 path(s) outstanding:
              d01/f00404-small.bin (size=255333 mirrored=true in_store=false local=0)
```

168 ms. `mirrored=true` means the index is correct and the file is right on disk;
`in_store=false` means the blob is gone.

### Why it does not recover, and why it is not cosmetic

Nothing re-imports a file whose bytes are already correct. `materialize` returns
early on a file that hashes right and queues no fetch; a master's scan finds
`le.hash == re.hash` and `continue`s without calling `import_one`. Not even the
4-hourly deep verify re-imports, because there is no mismatch to detect.

Every member runs the same sweep on the same schedule, so they lose the same blobs
at the same time. Measured on the 28-node fleet soak:

```
d03/d07/f00211-small.bin -> missing from the store on 28 / 28 nodes
d01/f00404-small.bin     -> missing from the store on 28 / 28 nodes
d16/f00029-mid.bin       -> missing from the store on 28 / 28 nodes
```

Existing members keep perfect copies on disk. But a **new member joining** asks for
those hashes and no peer can serve them, and a member that loses or corrupts one of
those files **cannot self-heal** from the fleet. That is a data-availability fault,
not a mislabel.

### The fix

1. **`GcProtect::note_added`** — every hash this node puts in the store (import,
   completed download, re-import) is protected for `RECENT_PROTECT_SECS` (10 min)
   independently of the snapshot, which is far longer than the ~120 s refresh, so a
   sweep can no longer outrun a refresh. Unit-tested through the real
   `add_protected` callback; red without it.
2. **Re-import on detection** — when the health pass finds a file whose bytes on
   disk are correct but whose blob is missing, it re-imports from disk
   (`reimport_local`) and only then counts it present. Crediting it *without*
   restoring it would report `Healthy 100%` over content the share cannot hand out
   — #17's rule inverted. Repairs damage already done, whatever the cause.
3. **Health consults the disk before docking a file**, and repairs the stale index
   row it finds, so an index that merely lagged no longer costs a permanent
   percent. (With the `size - 1` floor and integer truncation, one such path turned
   a complete share into `Syncing 99%`: observed at `394287/394290 bytes`.)

`tests/health_quiesce.rs` covers 3; `engine::tests::gc_protects_blobs_stored_since_the_last_live_set_refresh`
covers 1. **2 has no tier-1 test**: neither `Blobs::delete` nor `gc_run_once` is
public in iroh-blobs, so no test can take a blob away the way GC does without a
fourth vendored patch hunk. It is covered by the fleet soak only.

### How it was mis-attributed twice

Worth recording, because both were process errors rather than analysis errors —
see the lessons in `docs/testing.md`.

First it was blamed on GC by reading a timestamp wrong: the drop was logged at
t+3544 s and the sweep placed at "t+3539", when the sweep actually runs at t+3600.
Then GC was *exonerated* on that same 56 s gap plus a true-but-irrelevant argument
(the live set is built from `Query::all()`, a superset of health's
`single_latest_per_key` view — which constrains a refresh's *contents* and says
nothing about its *age*, which is the actual defect). Both readings survived
because the samples recorded *that* a node was short and never *why*. One `debug!`
naming the outstanding paths and their failing predicate settled it in one run.

The maintainer's live share — `Healthy 100%` for four hours across four sweeps —
was the control that showed the published "every device drops to 98% after an hour"
claim was wrong. A real share is quiescent, so nothing is stored in the 120 s
before a sweep and nothing is lost. It takes sustained write activity to hit this.

---

## 34. A removed share keeps reconciling — the pass outlives the share

**Where:** `engine::Engine::remove_share` / `engine::ReconcileJob`, and the
daemon's `reconcile_loop`.

### What actually happens

Remove a share in the GUI. The share disappears from the engine map, its rows are
deleted from the DB, its seed is deleted from the keystore, and its doc is left.
`ListShares` returns nothing, so the GUI *and* `seed-cli list` both correctly
report no shares.

The daemon then keeps syncing that share. It writes files back into the folder
the user just detached, dials peers for content, and — because the reconcile loop
is sequential — stalls every *other* share for as long as it runs.

Field report: a share removed at 11:11 was still being reconciled at 11:26, the
daemon logging one `skip syncing <path> (will retry)` every ~10 s while
re-materializing a folder the origin member had deleted, with the UI showing zero
shares throughout. It only stopped when the process was killed.

### Why

A `ReconcileJob` is a **snapshot**. `make_reconcile_job` clones the doc, folder
path, blob store, downloader, in-flight map and roster into it under the engine
lock; `run()` is then deliberately executed *off* the lock, so the hashing and
blob streaming don't freeze IPC. That is the right design, and it is why nothing
the engine subsequently does to `ShareState` can reach a pass already running:

- dropping `ShareState` doesn't — the job holds its own clones;
- `doc.leave()` doesn't — it stops live sync on *the state's* handle, not the
  job's clone, and local reads keep working either way;
- the `publishing` gate doesn't — it only prevents the *next* job being built.

`remove_share` did none of the three things that would have worked: it never
raised a cancel signal, never called `cancel_downloads_for_share` (which
`set_paused` had called for exactly this reason since it was written), and had no
way to abort the task.

Two things then turned a leak into an unbounded one:

1. The slow-pass watchdog (#5's diagnostic) logged `pass still running after Ns`
   once a minute and was explicitly *"diagnostic only — the pass is not
   aborted."* Nothing else bounded a pass, so an unbounded pass was unbounded in
   practice.
2. `self_heal_file` re-dialed the same unreachable provider **once per path**,
   each dial costing up to `SELF_HEAL_DIAL_SECS` (15 s). Against a peer with no
   addressing information, a folder of N files became N × 15 s of stall — which
   is why the pass never reached its end and the watchdog never stopped warning.

`set_paused` had the same hole in smaller form: pausing cancelled the downloads
but left the pass merging, materializing and publishing to the end of its walk.
`set_paused_all` / `set_sync_suspended` likewise stopped only downloads.

### The fix

- `ShareState` owns an `Arc<AtomicBool>` cancel flag, cloned into every
  `ReconcileJob` built from it. `run()` checks it at the top of each per-file
  loop iteration and returns `ReconcileCancelled`, a marker error the daemon
  logs quietly and — crucially — commits nothing for, so a cancelled pass cannot
  re-create `sync_index` rows for a share whose rows were just deleted.
- `remove_share`, `set_paused(true)`, `set_paused_all(true)` and
  `set_sync_suspended(true)` raise it (and cancel downloads). The flag is cleared
  in `make_reconcile_job`, which keeps a single invariant — *the flag only ever
  stops the pass running right now* — instead of a reset on every resume path.
  Both the setters and the clear run under the engine lock, so a cancel can't be
  lost to a rebuild race.
- The watchdog now gives up at `RECONCILE_PASS_HARD_TIMEOUT` (30 min). Abandoning
  is safe: nothing is committed and the next tick rebuilds the job, redoing the
  work idempotently. This also bounds the collateral stall on other shares.
- `self_heal_file` remembers providers that failed to *connect* for the rest of
  the pass and skips them, so an unreachable peer costs one dial per pass rather
  than one per file. A provider that connects but can't serve a given blob is not
  marked dead.

`tests/share_removal.rs` covers it, including a positive control (an untouched
pass still completes) and a poisoning check (the pass after a resume runs
normally). With the cancel check disabled, the removal test fails with
*"a pass whose share was removed ran to completion"* — the production symptom.

### Not fixed here

The folder in the field report was being *resurrected* because this node's
replica still held those entries and it could not reach the origin to learn about
the delete — it self-heals what it believes exists. That is #10/#12 territory and
is unchanged. This entry is only about the removed share continuing to act at all.

## 35. A flapping share disarms the #23 self-heal ladders

**Where:** `crates/seed-core/src/engine.rs` (`EpisodeClock`, `ConnHeal`,
`connectivity_recoveries`).

**Field incident (2026-08-26).** A two-member share (Windows box + Linux laptop)
where **neither host accepted inbound QUIC** — the Windows service had no
firewall rule (services never get the interactive prompt; the MSI now installs
one, see `windows-packaging.md` §3) and the laptop ran default-deny ufw — so
every direct dial failed and connectivity lived entirely on relay-coordinated
holepunching. When that path wobbled, the share settled into a stable ~25 s
**flap**: a stray presence beat got through every ~30–60 s (often via the
rendezvous bootstrap dial itself), marked the peer online for one 20 s TTL, then
silence again. `seed-cli peers` oscillated `online=true path=direct` ↔
`online=false` for over an hour; both GUIs truthfully showed the other member
offline most of the time.

**Why the ladders never fired.** Both #23 ladders act only on a *sustained*
fault — `isolated()` for `ISOLATION_HEAL_SECS` (120 s), presence-silent for
`PRESENCE_GAP_HEAL_SECS` (90 s) — and both tracked their episodes with a clock
that reset to `None` the instant the raw predicate read healthy. One delivered
beat reads healthy for a whole TTL, so a flap faster than the thresholds reset
the clocks on every blip: the share sat degraded indefinitely with every ladder
disarmed, while the rendezvous lookup (correctly) burned a dial every ~2 min —
the observable signature is `"no reachable member; bootstrapping from master"`
every ~2 min in a steady stream (healthy baseline: zero such lines). A second
distortion: `force_relay_fallback` was recomputed per tick from the raw
predicate, so each blip released it and the relay watchdog logged **"custom
relay reachable again"** — those lines track share reachability, *not* relay
health, which sent the 2026-08 diagnosis chasing an innocent relay.

**Fix.** Episode tracking moved into `EpisodeClock`, with asymmetric hysteresis:
an episode starts on the first faulty observation, but only ends after the
condition reads healthy *continuously* for `HEAL_CLEAR_SECS` (60 s = 3× the
presence TTL, so no single beat can clear it), and elapsed accrues from the
episode's original start straight through blips. Both ladders and
`any_partitioned` (→ `force_relay_fallback`) now key off episode state, so under
a flap the WARN fires once, the presence rebuild + doc re-kick retry every
`PRESENCE_REBUILD_MIN_SECS`, and the public-relay fallback stays latched instead
of thrashing. Episode end is now logged (`"members reachable again — partition
episode over"`) so an outage reads as a bracketed episode. `on_resume` still
resets the clocks outright — resume is a known teardown, not a flap. Unit tests:
`heal_episode_survives_flap` (a 25 s-period flap accrues past both ladder
thresholds without ever clearing), `heal_episode_clears_only_after_sustained_health`,
`heal_episode_noop_while_healthy`.

**Cost.** On a genuine recovery the episode lingers ≤ 60 s, worth at most one
redundant presence rebuild (idempotent) and one extra minute of public-relay
fallback. Both harmless by design ("adding relays never strands a node").

## 36. A long-running endpoint stops reaching a live member; the #23/#35 ladders cannot heal it

**Status: FIXED in 0.7.4 (2026-09-04) — pending field confirmation.** Full evidence and
the plan: `docs/connectivity-plan.md`.

**Where:** iroh endpoint state inside the daemon process (not the engine roster,
not the network). `crates/seed-core/examples/dial_probe.rs` is the control
experiment.

Two-member share (bigDev ↔ xpsTop, the latter remote over the Nullgate overlay).
Nine days after the last restart, every dial from bigDev's daemon to xpsTop times
out, presence from xpsTop never arrives, and the #23/#35 ladders cycle every ~6 min
(rebuild presence → re-kick doc sync → force relay fallback → "reachable again" on
a stray inbound contact → repeat), ~2000 log lines a day. A **fresh** endpoint on
the same box, with the daemon's exact relay config and token, connects to xpsTop
in 0.3 s over every ALPN. The fault is per-process transport state; a daemon
restart is the only thing that has ever cleared it, which is also why each earlier
round (#23, #35) looked fixed when verified right after a restart and degraded
again within 1–3 days.

**Fix (0.7.4).** A third, transport-level ladder in `connectivity_recoveries`,
keyed on the signature itself rather than on isolation: the roster now records
doc-sync outcomes by *direction* (`Origin::Connect` = our dial, `Origin::Accept` =
theirs) plus a rendezvous-freshness signal, and `outbound_dead` fires when members
are provably alive (any contact, an inbound sync, or a rendezvous record published
within 10 min) while ≥ 3 consecutive outbound dials have failed. Rung 1 after
300 s: `Endpoint::network_change` (the `on_resume` rebind) + presence rebuild +
doc re-kick. Rung 2 after 600 s: `Engine::rebuild_transport` — tear down and
respawn the whole iroh node in-process (same `node.key`, same stores, every share
reopened from the DB), spaced ≥ 15 min and doubling to 2 h while the fault
persists; in-flight passes from before the rebuild are fenced off by an engine
generation counter. Rung 3: two consecutive failed rebuilds set
`transport_fatal`, and the daemon exits with code 3 for its supervisor (Windows
service recovery is now provisioned by the service itself at start; systemd unit
already has `Restart=on-failure`). `seed-cli peers` shows `dial=ok Ns ago` /
`dial=FAIL Ns ago (…)` per member so the signature is visible without the log.
Relay handling is deliberately untouched: the probe proved the relay config was
not the fault, and members must work regardless of how each is configured.
Suite: `transport_rebuild` (same endpoint id, shares reopened, sync both ways,
second rebuild, stale-generation fence). Unit:
`outbound_dead_needs_alive_members_and_repeated_dial_failures`.

**Not fixed here:** the underlying iroh wedge (which candidate/relay state goes
stale) is still uncaptured — step 0 of `docs/connectivity-plan.md` (run the
service with `iroh=debug` until the next episode) stands, and the roaming-peer
soak from that plan is still to write. The rung-2 rebuild is the remedy, not the
diagnosis.

## 37. A share whose folder is on a removed drive kills the daemon on every start — silently

**Status: FIXED (2026-09-17).** Suite: `missing_folder` (`--ignored`).

**Where:** `Engine::open_share` / `Engine::reload_shares`
(`crates/seed-core/src/engine.rs`), `run_service` (`crates/seed-daemon/src/service.rs`).

Observed on the Windows dev box the day its `D:` drive was removed. The only share
on the machine had its root at `D:\SEED_Share`. From then on every service start
died about one second in, before a single share was listed:

```text
ERROR seed_daemon::service: daemon serve error: The system cannot find the path specified. (os error 3)
```

The GUI could not reach the pipe and showed "daemon not started"; Windows showed
nothing at all. Three things had gone wrong at once:

1. **The engine created the folder on open.** `open_share` ran
   `std::fs::create_dir_all(folder)` before anything else, for every caller —
   create, add, *and reload*. On a missing drive that fails (`ERROR_PATH_NOT_FOUND`).
   On a drive that is merely unplugged, or a folder the user moved, it *succeeds* —
   and quietly conjures an empty root. That second case is the dangerous one: the
   reconcile pass tombstones every indexed path a full scan no longer sees on a
   master (`(None, Some(re))` with `base == replica` → `tombstone`), so an empty root
   under a populated index is indistinguishable from the user deleting every file,
   and every member follows.
2. **One share sank all of them.** `reload_shares` propagated the open error with
   `?`, so a single bad share took down the whole daemon, including shares whose
   folders were fine. (The keystore fault of #18 had already been given the right
   shape — hold the share inert, keep going, retry — but only for that one cause.)
3. **The service reported a clean stop.** `run_service` logged the error and then
   set `Stopped` with exit code 0. The SCM recorded no failure, wrote no 7024/7034
   event, and never fired the failure actions the service had just provisioned for
   itself. Nothing in the event log pointed at the daemon.

**Fix.** The inert-share mechanism of #18 is generalized: `InertShare` carries an
`InertCause` (`KeyLocked` | `FolderMissing`). On reload, a share whose folder is
not a directory is held inert with `FolderMissing` — listed, never reconciled,
nothing created on disk — and the other shares load normally. `open_share` no
longer creates the folder; `create_open` and `add_share_open` do it themselves,
since there the user has just chosen the path. `make_reconcile_job` refuses to run
against a root that has vanished mid-run (one ERROR per episode, INFO when it is
back) and `list_summaries` reports such a share as `FolderMissing`, ranked above
every other status including Paused. `retry_inert_shares` (formerly
`retry_locked_keys`) re-checks every 30 s and reopens the share when the folder is
back — **unless it is back empty while the index still holds files**, in which case
it stays inert with a one-time WARN naming the cure (restore the content, or remove
and re-add the share, whose fresh empty index makes an empty folder safe). The
status is surfaced in the GTK GUI ("Folder missing — reconnect the drive to
resume", with a toast + OS notification once per episode and a tray tooltip line),
the CLI (`FolderMissing`) and Android. The service now reports a service-specific
exit code when `serve` fails, so Windows logs the failure and applies the
recovery actions.

**Recovering an install already hit by this** (the pre-fix daemon): the daemon
cannot start, so the share row has to be cleared by hand: stop the service, back
up `state.db`, delete the share's rows from `shares`, `sync_index`, `peer_health`
and `peer_names` (what `Db::remove_share` does), start the service, re-add the
share to a new folder. The master seed in the keystore and the replica in
`docs.redb` are untouched by this.

**Not fixed here:** `sync_index` on that box held ~3.5 k rows for share ids no
longer in `shares` — orphans from earlier removals that did not go through
`Db::remove_share`. Harmless, but worth a startup sweep.

## 38. A member lists a blob it cannot serve, reads 100%, and refuses every fetch of it forever

**Status: FIXED (2026-09-17).** Suite: `serve_repair` (`--ignored`).

**Where:** the health pass in `ReconcileJob::run` and `Engine::repair_refused_blobs`
(`crates/seed-core/src/engine.rs`); the provider-event watcher in
`crates/seed-core/src/node.rs`.

Observed on the maintainer's own share the day after #37. One member (xpsTop) was the
only complete copy left; two members were newly added and both parked at
`Syncing 89%` for hours. Every fetch of the same 44 files — all small, all older than
the rest — failed on the requesters with

```text
skip syncing phoenix-master.xcf (will retry): self-heal phoenix-master.xcf: fetch 476f91de…: io: stream reset by peer: error 3
```

3,095 times in 40 minutes. `error 3` is the vendored provider's `ERR_INTERNAL`: it is
what `handle_write_result` sends when `export_bao` fails, which includes "the store
lists this hash but cannot read its bytes" (an owned `data/<hash>.data` deleted by a
pre-#33 GC sweep or a cleanup; a by-reference entry whose file moved). The requester
only ever sees the reset. The files were on the serving member's disk the whole time.

Two things kept it stuck:

1. **Health trusted the listing.** The pass credited a file on
   `indexed && Blobs::has(hash)`. `has` is a metadata lookup, so a broken entry still
   answers yes, the member reads `Healthy 100%`, and the #33 re-import never runs —
   it was gated on `has() == false`.
2. **The serving member never learned it was refusing.** The provider resets the
   peer's stream and moves on; nothing on the serving side recorded which hash it
   could not export, so there was no trigger for a repair and no line in its log.

**Fix.**

- **Servability is proved, not assumed.** The health pass reads the first chunk of
  every listed blob through the store (`export_chunk`, the same operation a peer's
  fetch performs) before crediting it. Proved hashes are cached per share
  (`ShareState::servable`) so steady state is still one metadata check per file; a
  deep verify clears the cache. A listed-but-unreadable blob falls into the existing
  disk check and is re-imported from the folder by reference — `finish_import_impl`
  rewrites the entry's data location unconditionally, so the repair needs no delete.
- **A refused fetch is the trigger.** The node now passes an `EventSender` to
  `BlobsProtocol` with `get`/`get_many` in `NotifyLog` mode and drains the stream:
  a `TransferAborted` records the hash in `IrohNode::refused`. Each daemon tick,
  `Engine::repair_refused_blobs` probes each such hash with a read (a peer hanging
  up aborts a transfer too), finds the file that carries it — the share's index
  first, the replica second — re-imports it, and logs the repair. Debounced to one
  probe per hash per 60 s.
- **The store itself had to change for the repair to take** (vendored iroh-blobs
  hunk 3, `vendor/README.md`). Making the engine re-import was not enough; the
  red-then-green run exposed three store behaviours, each of which alone kept the
  refusal permanent: (a) a hash's in-memory handle, once `Poisoned` — by a failed
  open *or* by the entity's idle `persist`, whose `take()` leaves every state
  poisoned expecting a recycle that is skipped while anything holds a reference —
  was never reloaded, so even a fixed DB entry stayed unreadable until restart;
  (b) an import over an existing entry is *merged*, and the merge keeps `Owned`
  over `External`, so re-importing the file by reference left the DB pointing at
  the missing owned data file; (c) `observe` on a poisoned handle panicked the
  store's actor thread. The hunk reloads a poisoned handle on next use, replaces
  (not merges) the entry when the import lands on a poisoned handle, lets a
  completed import supersede the poison, and returns an empty bitfield instead of
  panicking. (a) also explains how xpsTop refused files it held intact on disk:
  no data loss is needed, only a handle poisoned while a peer's stream pinned it.
- With all of it in place the field case resolves on its own: the complete member
  repairs each of the 44 blobs on the first refused fetch (the test does it in
  under four seconds), and the newcomers finish on their next pass. Nothing
  happens on the 89% machines.

The broken state is reproducible with public store APIs (import the same content in
`Copy` mode, which rewrites the entry to an owned data file, then delete that file),
so unlike #33's GC case this has a tier-1 red-then-green suite.

**Not fixed here:** the requester still cannot say *which member* refused; the fetch
error names the hash and the file but not the provider. The planned "what is
syncing right now" tooltip should carry both.
