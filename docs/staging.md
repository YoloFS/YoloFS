# Staging-Commit Layer

The staging layer intercepts all writes and redirects them to a sharded
inode store (`.yolofs/inodes/<shard>/<ino>`). Changes are invisible to the
lower filesystem until an explicit `commit`. An `abort` discards them
instantly.

## Design Invariants

Two invariants simplify the kernel-side design. Both are **enforced** in
the kernel, not merely assumed.

1. **No open file handles during view replacement.** Snapshot, restore, and
   travel ioctls reject with `-EBUSY` if any staged-write fds are open
   (`sbi->staging_fd_count > 0`; an open counts when its access mode has
   the `O_WRONLY`/`O_RDWR` bits, which includes access mode 3).
   The CLI naturally satisfies this by taking snapshots between `yolo run -- <cmd>`
   invocations, never while agent processes are running. This means
   `sbi->gen` cannot change while any staging fd is open, so the
   COW decision can be made once at `open()` time — the write and mmap
   paths are pure pass-throughs with zero staging logic.

2. **Staged child dentries are pinned.** When the first
   staged entry is added to a directory, the child dentry is pinned with
   `dget()`, keeping it in the dcache. The overlay state
   (`backing` + `pinned` in `yolo_dentry_info`) lives on the VFS dentry
   (via `d_fsdata`), so it survives dentry cache pressure naturally.
   Pinned child dentries hold a ref on `dentry->d_parent`, which
   transitively keeps the parent inode alive through
   VFS refcounting — no `igrab()` is needed. Pins are released in bulk by the
   restore/travel ioctls (`YOLO_IOC_RESTORE` with an empty tree for
   commit/abort, `YOLO_IOC_TRAVEL` for travel — both via
   `yolo_dentry_unpin_all`) and during
   `kill_sb` (unmount) via a recursive dentry tree walk from
   `sb->s_root`. Directories are never COW'd, so their inode
   identity (keyed by `lower_inode` in `iget5_locked`) is stable for
   the entire staging session.

## Concepts

| Term                  | Meaning |
| --------------------- | ------- |
| **base**              | Always `/` — the entire root filesystem, read-only from YoloFS's perspective until commit. |
| **inode store**       | `.yolofs/inodes/` — a sharded store of inodes. Each entry lives under a shard directory: `inodes/<ino/100>/<ino>` (e.g., `inodes/0/1`, `inodes/0/2`, ..., `inodes/1/100`). Shards keep each directory small (~100 entries) for fast ext4 htree lookups. Regular files and symlinks are stored as inodes; directories created by `mkdir` are empty directory inodes (children live in their own entries). No mirrored directory tree. |
| **staged dentry list** | Per-directory set of pinned staged VFS dentries, identified by `pinned == true` in the VFS `d_children` list. Each pinned dentry carries overlay state in its `yolo_dentry_info`. Records which children are added, modified, deleted, or renamed. This is the kernel's source of truth. |
| **journal**           | `.yolofs/journal` — append-only log of all mutations. Written by the kernel, read by the CLI for commit/abort/review. The kernel never reads it back. |
| **mount point**       | `.yolofs/mnt` — symlink to the runtime mountpoint for the agent's view. Shows the merged base + staged changes with permission gating applied. |
| **commit**            | CLI reads the journal and applies all operations to the base filesystem. |
| **abort**             | CLI clears journal + inode store contents. O(1). |

## Inode Store Ownership

The inode store directory (`.yolofs/inodes/`) and journal file (`.yolofs/journal`)
are created by the CLI during `yolo mount` and are owned by the calling user.
This means all kernel-side VFS operations on the inode store (create, mkdir,
open, lookup) run under the user's own credentials — no credential override
is needed. The YoloFS permission gating layer controls access through the mount
point separately (see [permissions.md](permissions.md)).

## Durable Artifact And Restored View

`.yolofs/journal` plus `.yolofs/inodes/` is the durable staging artifact. The
mount is an in-memory projection of that artifact: pinned dentries are rebuilt
on mounting an existing session by parsing the journal in userspace and
calling `YOLO_IOC_RESTORE`. The ioctl receives the serialized current tree,
the latest P/T generation, whether the trailing live segment contains S/D/R
records, and two distinct ino high-water marks: `alloc_ino_floor` (the maximum across
every journal S record, including dead segments) and `cow_ino_floor` (the
maximum at or before the latest marker). `alloc_ino_floor` re-arms the allocator —
`next_ino` must clear every ino ever allocated, because dead-segment and
deleted-live inodes still occupy the store until commit/abort cleans them.
`cow_ino_floor` is the content boundary for COW stamping (store inos are
monotonic, so any ino above it was created by the live segment). The two
coincide exactly when the live segment has no S records; neither is derivable
from the tree, which omits inos whose files were later deleted or
renamed-over. The ioctl writes no journal record.

Restore runs for every surviving artifact, including an empty current tree,
because generation continuity is independent of whether anything is currently
staged. The kernel rejects restore and travel while staging write fds are
open. Both operations replace the view through the same guarded helper.
RESTORE stamps each injected staged inode by `cow_ino_floor`: inos at or
below the floor (content retained by a snapshot) stamp one generation behind
the restored current generation, so their first post-remount write re-COWs
instead of mutating snapshot content; inos above it (the live segment's own
edits) stamp at the current generation and resume write-in-place — no
spurious re-COW after a remount. TRAVEL passes floor 0, so its whole injected
view stamps at the newly created travel generation, preserving travel's
existing write-in-place behavior. If injection fails partway (e.g. base
drift broke a redirect), the kernel quiesces again, so a failed restore or
travel always leaves the clean base view, never a partial overlay.

While the artifact is unmounted, the base can drift. In particular, a rename
redirect's base source can disappear. Such a restore fails; the CLI tears down
only the attempted live view and leaves the artifact untouched for
`yolo review`, `yolo commit`, or `yolo abort`.

View lifecycle and artifact disposition are orthogonal. `mount`, `unmount`,
and `remount` create or tear down the live view; unmount never commits,
aborts, or deletes `.yolofs/`. `commit` and `abort` work with or without a
live view. When a live view exists, they restore it to base before changing
base or clearing the artifact.

## Storage Layout

```
yolofs.toml                       # config file in CWD (mount options + rules)
.yolofs/                          # created by `yolo` in CWD
├── journal                      # append-only journal (all ops)
├── inodes/                      # sharded inode store
│   ├── 0/                       # shard 0 (inodes 0–99)
│   │   ├── 1                    # inode: content of some file
│   │   ├── 2                    # inode: content of another file
│   │   └── ...
│   ├── 1/                       # shard 1 (inodes 100–199)
│   │   └── ...
│   └── ...
└── mnt -> /run/user/<uid>/yolofs/...  # symlink to runtime mountpoint
```

## In-Kernel State

All staging state lives in the structures below. Nothing is shared
across mounts. The two design invariants (no open fds during snapshot,
staged child dentries pinned) keep the state minimal: the file struct carries
one staging field, `counted` (its `staging_fd_count` ref); all other staging truth lives in the overlay
state on pinned VFS dentries, identified by `pinned == true` in the
VFS `d_children` list.

**Per-superblock** (`yolo_sb_info.staging`, a `struct yolo_staging`) — one instance, lives for the mount:

| Field | Purpose |
|-------|---------|
| `inodes_dir` | Pinned path to `.yolofs/inodes/` |
| `journal_file` | Open file handle to `.yolofs/journal` (`O_APPEND`). The kernel only appends; it never reads the journal back. |
| `sem` | rw\_semaphore serializing COW / re-COW, snapshot, and journal writes |
| `next_ino` | Atomic counter for inode names (`1`, `2`, …). Mount-time restore advances it to the maximum inode id across every journal S record, including dead segments. |
| `gen` | Atomic counter, starts at 0 on a fresh artifact and is restored from the journal for a surviving artifact. Bumped by each snapshot and travel ioctl. Compared against `staging_gen` on the inode at open time to decide COW / re-COW. |
| `fd_count` | Atomic counter of opens taking the staged-write path (access mode includes `O_WRONLY`/`O_RDWR`, so mode 3 counts); release decrements per the open-time record (`yolo_file_info.counted`). Snapshot, restore, and travel reject with `-EBUSY` when > 0. |
| `dirty` | Boolean flag set on every data journal write (S/D/R), cleared on snapshot or travel. Used by `YOLO_SNAPSHOT_IF_CHANGED` to skip empty auto-snapshots. |

**Per-inode** (`yolo_inode_info`) — one per cached inode:

| Field | Purpose |
|-------|---------|
| `lower_inode` | Pointer to the lower-FS inode (base file at lookup time). Not updated after COW — stale but harmless. Used only for `evict_inode` cleanup and directory permission pass-through. |
| `staging_gen` | `u16` COW generation. Set to `sbi->gen` when the inode is staged or COW'd. Compared at open time to decide COW / re-COW. |

The staging state lives on the VFS dentries (via `d_fsdata`), not on the
directory inode. Directories are never COW'd, so their inode identity is
stable for the entire staging session. The COW generation for regular
files is tracked on the inode (`staging_gen` in `yolo_inode_info`), not
on the dentry.

**Per-dentry** (`yolo_dentry_info`) — one per cached dentry:

| Field | Purpose |
|-------|---------|
| `lower_path` | Resolved path to the backing file for positive dentries — either `inodes/<ino>` or the base file. Updated in-place by COW. Redirect entries point at the base source. Lookup-miss negatives and tombstones keep `lower_path` empty. |
| `backing` | `enum yolo_backing`: **STAGED** (1 — staged in `inodes/<ino>`), **BASE** (2 — zero-copy rename redirect to base path), **NONE** (3 — no backing). |
| `pinned` | `bool` — whether this dentry is pinned (staged). A dentry is staged iff `pinned == true`. Ground state: `backing=BASE, pinned=false`. |

**Per-file** (`yolo_file_info`) — one per open file descriptor:

| Field | Purpose |
|-------|---------|
| `lower_file` | Open file handle to the lower file. Always points at the correct inode (COW is resolved at open time, not deferred to write). |
| `counted` | `bool`, set when the open took a `staging_fd_count` ref; `yolo_release` drops the ref exactly when set. |

`counted` is the only staging field. Because no fd spans a snapshot boundary
(enforced by `staging_fd_count`), the file handle established at open
time is valid for the lifetime of the fd.

## Path Resolution

### Dentry State

Two fields define dentry state (`yolo_dentry_info`):

- `backing` (`enum yolo_backing`): **STAGED** (1) — content staged in `inodes/<ino>`.
  **BASE** (2) — zero-copy rename redirect to a base path via `lower_path.dentry`.
  **NONE** (3) — no backing (ground state or tombstone).
- `pinned` (`bool`): whether the dentry is staged.

A dentry is staged iff `pinned == true`. The ground state is
`backing=BASE, pinned=false` — the dentry follows the base filesystem.
Set by `d_init` and `yolo_dentry_unpin`.

- **Staged inode**: `backing=STAGED, pinned=true`. Content staged in `inodes/<ino>`.
- **Redirect**: `backing=BASE, pinned=true`. Zero-copy rename redirect
  to a base path via `lower_path.dentry`.
- **Tombstone**: `backing=NONE, pinned=true`. Hides any base entry at this
  path. `NONE` exclusively means tombstone — ground state uses `BASE`.

Only positive staged dentries carry a populated `lower_path`. Ground-state
lookups that miss in base and pinned tombstones both remain negative dentries
with an empty `lower_path`; later VFS operations must not assume a negative
dentry can be reopened through `lower_path`.

The `d_type` is derived on-the-fly from `d_inode(dentry)->i_mode` via
`fs_umode_to_dtype()` for readdir only. It is not stored in the dentry
state or the journal.

Callers read `YOLO_D(d)->backing` and `YOLO_D(d)->pinned` directly.

**Wire format**: The travel ioctl serializes dentry state as a `tag:u8`
followed by variant-specific payload. Tags match `yolo_backing` values:
STAGED → `ino:le32`; BASE → `path_len:le16 path:u8[path_len]`;
NONE → nothing. Tombstones are identified by `backing == NONE`.
Scaffold dirs (userspace `end = None`) are encoded as BASE with `path_len=0`.
The full recursive travel tree format is documented in
`docs/plans/33-dentry-state-redesign.md`.

**Lookup** (`yolo_lookup`) — called by the VFS when no cached dentry
exists. All staged entries are pinned in the dcache, so `lookup_fast()`
finds them before `->lookup()` is ever called. When `->lookup()` runs,
the name is guaranteed to be unstaged — it falls through directly to
the base filesystem. A base hit stores the resolved backing path on the
positive dentry; a base miss adds a negative dentry and drops the temporary
lower lookup ref immediately:

```
yolo_lookup(dir, dentry):
    # d_init already set up d_fsdata — no manual allocation needed.
    lower = base_lookup(dir, dentry->d_name)   # returns a positive or negative dentry
    lower_path = { dentry: lower, mnt: lower_mnt }
    interpose(dentry, lower_path)
    return NULL
    # No perm work here — access is resolved live (walk up d_parent) at check
    # time, not cached at lookup. See permissions.md "Why Walk Live".
```

**Readdir** merges the staged dentries with the base directory:

```
yolo_readdir(dir):
    # Phase 1: walk d_children with d_lock pin-and-release pattern.
    for child in parent_dentry->d_children (via d_lock):
        if !YOLO_D(child)->pinned:
            continue
        if YOLO_D(child)->backing == YOLO_BACKING_NONE:
            continue    # negative dentry
        dir_emit(child->d_name,
                 d_inode(child)->i_ino,
                 fs_umode_to_dtype(d_inode(child)->i_mode))
    # Phase 2: emit base entries not overridden.
    for entry in base_readdir(dir):
        result = d_lookup(dir_dentry, &entry.name)
        if result and YOLO_D(result)->pinned:
            dput(result)
            continue   # overridden by staged entry
        if result:
            dput(result)
        dir_emit(entry.name)
```

The staged dentry list is the kernel's in-memory source of truth. The
journal persists it on disk for the CLI. The kernel never reads the
journal back.

## Open / Read / Write Path

The backing file (staged inode or base file) is determined at **lookup**
time via the dcache. `open()` receives a dentry already pointing at
the right lower inode.

COW and re-COW are resolved at **open time**, not deferred to the first
write. Because no fd spans a snapshot boundary (enforced by `staging_fd_count`),
`sbi->gen` is stable for the lifetime of the fd, so the decision
made at open time is final. This makes `write_iter` and `mmap` pure
pass-throughs with zero staging logic.

Staging publications that involve COW or re-COW (staging a dentry,
updating the dentry's lower path, and appending the journal
record) are serialized under `staging_sem` and must succeed as a unit.
If any step fails (e.g., journal append), the operation fails and the
previous mapping remains authoritative.
Create/mkdir/symlink/unlink/rmdir/rename are already serialized by the VFS
`inode_lock(dir)` and do not need `staging_sem`.

```
yolo_open(inode, file):
    if file->f_flags & (O_WRONLY | O_RDWR):
        if YOLO_D(dentry)->backing == YOLO_BACKING_STAGED && YOLO_I(d_inode(dentry))->staging_gen >= sbi->gen:
            // Inode is current — open it directly (O_TRUNC truncates in place).
            down_read(staging_sem)
            atomic_inc(staging_fd_count)
            up_read(staging_sem)
            file_info->lower_file = yolo_open_staged_lower(dentry, file->f_flags)
            file_info->counted = true          // on successful open

        else:
            // Needs COW (base file, redirect, or stale inode).
            // yolo_do_cow copies from dentry's current lower_path
            // to a fresh inode. With O_TRUNC, creates an empty inode.
            down_write(staging_sem)
            // Re-check kind under sem — a concurrent open may have
            // already COW'd this file since our check above.
            atomic_inc(staging_fd_count)
            new_file = yolo_do_cow(sbi, dentry, flags, O_TRUNC in flags)
            // yolo_do_cow appends the journal record first (a failed append
            // fails the open with nothing published), then updates: dentry
            // backing, YOLO_I(inode)->staging_gen, dentry lower_path
            up_write(staging_sem)
            file_info->lower_file = new_file
            file_info->counted = true          // on successful open

    else:
        // Read-only: open the lower file the dentry points to.
        file_info->lower_file = open(lower_file, O_RDONLY)

yolo_release(inode, file):
    // By the open-time record, not FMODE_WRITE: access mode 3 is counted
    // above yet carries no FMODE_WRITE.
    if file_info->counted:
        atomic_dec(staging_fd_count)

yolo_write_iter(kiocb, iov_iter):
    // Pure pass-through — COW already resolved at open time.
    lower_file->f_op->write_iter(...)

yolo_fallocate(file, mode, offset, len):
    // Pass-through to lower file if supported by the lower fs.
    lower_file->f_op->fallocate(lower_file, mode, offset, len)

yolo_mmap(file, vma):
    // Pure pass-through — COW already resolved at open time.
    lower_file = file_info->lower_file
    vma->vm_file = lower_file
    ret = lower_file->f_op->mmap(lower_file, vma)
    if ret:
        vma->vm_file = file   // restore on error
    else:
        fput(file)             // balance do_mmap's get_file
    return ret
```

**Three cases, in order of likelihood for agent workloads:**

1. `O_TRUNC` (most common: `>`, editors, code generators) → if the inode is
   current, truncate in place (reuses the same ino); otherwise COW
   creates an empty inode (zero copy).
2. `O_RDONLY` → open the resolved lower file (staged inode or base).
3. `O_RDWR`/`O_WRONLY` without truncate (rare: `sed -i`, `dd`, append) →
   COW at open if base file or stale inode; otherwise open inode directly.

## Create / Mkdir / Symlink Path

All creation operations allocate a new inode and stage the dentry with
`backing = YOLO_BACKING_STAGED` and `staging_gen = sbi->gen` so the
file is recognised as already staged (preventing a spurious re-COW on
next open-for-write):

```
yolo_create(dir, dentry, mode):        # mkdir/symlink differ only in the
    ino = next_ino++                   # inode created in the store
    create file inodes/<ino>
    journal(S, path, ino, a)           # pre = a: fresh create. Journal BEFORE
                                       # publishing; on failure drop the store
                                       # inode and fail the op (path is taken
                                       # from the still-negative dentry).
    interpose(dentry, inodes/<ino>)
    yolo_dentry_pin(dentry, YOLO_BACKING_STAGED)
    YOLO_I(d_inode(dentry))->staging_gen = sbi->gen
    YOLO_I(d_inode(dentry))->staging_ino = ino
```

The journal append precedes the dentry publication (interpose + pin), matching
delete and rename: if the append fails, the create fails and nothing is visible
in the mount. The orphaned store inode is harmless, cleared on commit/abort. The
one post-journal fallible step is interpose's `iget` (rare ENOMEM); it leaves a
phantom `S` record for an empty orphan inode — the *safe* direction (at worst a
spurious empty file at commit, never a mount-visible change missing from the
journal).

`touch` (create + close, no write) produces an empty inode in the store —
visible in `yolo review` (`--diff` for the body) and cleanly discarded by abort.

## Delete / Rmdir Path

Delete creates a tombstone (negative dentry) and appends to the journal.
The kernel always tombstones regardless of whether the path had base
content — a spurious tombstone is harmless and cleaned up on commit/reset.

```
yolo_delete_entry(dir, dentry):   # serves both .unlink and .rmdir
    staged = YOLO_D(dentry)->pinned
    pre = target_preimage(dentry)   # pre-op backing, before the tombstone

    # Pre-allocate negative dentry before journal so we can fail cleanly.
    tomb = yolo_dentry_create(parent, name, namelen, YOLO_BACKING_NONE, NULL)
    if IS_ERR(tomb): return PTR_ERR(tomb)

    journal(D, path, pre)  # must be before d_drop (uses dentry path)

    if staged:
        yolo_dentry_unpin(dentry)   # reset to ground state + dput
    d_drop(dentry)
```

Subsequent lookup of the name finds the negative dentry in the dcache
and returns it as a negative dentry. The base file is untouched until commit.

## Rename Handling

Rename is decomposed into a delete of the old name + creation at the new
name. No file content is copied — only dentry metadata changes.

All renames — staged or redirect, file or directory — emit a single R
record.

```
yolo_rename(old_parent, old_dentry, new_parent, new_dentry):
    dst = join(new_parent, new_name)
    src = join(old_parent, old_name)

    # Capture both pre-op backings BEFORE any dentry state change.
    src_pre = target_preimage(old_dentry)
    dst_pre = d_is_positive(new_dentry) ? target_preimage(new_dentry) : a

    journal(R, dst, src, src_pre, dst_pre)

    # Always tombstone at the old name, pre-allocate before
    # any irreversible changes.
    tomb = yolo_dentry_create(old_parent, old_name, old_namelen, YOLO_BACKING_NONE, NULL)
    if IS_ERR(tomb): return PTR_ERR(tomb)

    # Build destination state.
    if YOLO_D(old_dentry)->backing == YOLO_BACKING_STAGED:
        # Carry forward the staged inode.
        yolo_dentry_pin(old_dentry, YOLO_BACKING_STAGED)
    elif YOLO_D(old_dentry)->backing == YOLO_BACKING_BASE:
        # Carry forward the redirect — base source is already in lower_path.
        yolo_dentry_pin(old_dentry, YOLO_BACKING_BASE)
    else:
        # Base file being renamed — becomes a redirect via lower_path.
        yolo_dentry_pin(old_dentry, YOLO_BACKING_BASE)

    # Clean up new_dentry if it was staged.
    new_staged = YOLO_D(new_dentry)->pinned
    if new_staged:
        yolo_dentry_unpin(new_dentry)

    d_drop(old_dentry)
    d_drop(new_dentry)
```

**Rename chains** (`mv a->b`, then `mv b->c`) work naturally: the second
rename finds the redirect state on `b`'s dentry, uses its dentry path as the
old path, and sets a new redirect on `c`'s dentry. The base source is
derived from `lower_path.dentry` — each rename is
recorded as a separate journal entry (the DirTree collapses chains into
minimal redirects at commit time).
**Roundtrip renames** (`mv a->tmp`, then `mv tmp->a`) are not
special-cased in the kernel: the final dentry is a pinned redirect whose
base source equals its own path — a harmless self-redirect (reads open
the base file, writes COW as usual). The journal records both R entries;
the CLI's tree builder collapses the chain into a no-op. Negative
dentries at intermediate positions (e.g. `/tmp` in a swap via third
path) are independently correct and unaffected.

**Rename + recreate** (`mv a->b`, then `touch a`) works because the new
`touch a` sees the tombstone pinned in the dcache and creates a new
staged inode that supersedes it. The rename emits `R(b, a)`, so the
journal sees `R(b, a)` for the rename, then `S(a)` for the recreate.

**Read after rename**: lookup of the new name finds the pinned dentry
in the dcache -> opens the base file via `lower_path` (or the
staged inode). Lookup of the old name finds the negative dentry ->
returns `-ENOENT`.

**Write after rename**: opening for write triggers COW at open time. The
base file is copied into a new inode; the dentry's backing changes
from `YOLO_BACKING_BASE` to `YOLO_BACKING_STAGED`.

Commit and abort handling for renames is covered in
[Staging Operations](#staging-operations-userspace).

## Readdir (Merged Directory Listing)

`readdir` (`iterate_shared`) presents a merged view: staged entries
first, then base entries that aren't overridden.

**Fast path — staging disabled**: when staging is disabled or the
inodes directory is not set up (`!sbi->staging || !sbi->inodes_dir.dentry`),
the merge is unnecessary — every base entry passes through unchanged. In
this case `yolo_readdir` delegates directly to
`iterate_dir(lower_file, ctx)`, identical to the non-staging path. The
lower filesystem manages `f_pos` itself, so the cost matches native.

**Merge path — staging enabled**:

```
yolo_readdir(dir, ctx):
    if !sbi->staging || !sbi->inodes_dir.dentry:
        return iterate_dir(lower_file, ctx)   # fast path

    # Phase 1 (yolo_emit_dirents): keep a per-open cursor dentry in
    # d_children and resume from cursor successor on repeated calls.
    # This is robust against sibling-list mutations.
    for child in staged_children_from(cursor_or_head):
        if !YOLO_D(child)->pinned or YOLO_D(child)->backing == YOLO_BACKING_NONE:
            continue
        dir_emit(ctx, child->d_name,
                 d_inode(child)->i_ino,
                 fs_umode_to_dtype(d_inode(child)->i_mode))

    # Phase 2 (yolo_fill_base): emit base entries not overridden by a
    # pinned overlay entry (staged file, tombstone, redirect). Uses one
    # d_lookup() (O(1) dcache hash) per base entry.
    lower_file.f_pos = file_info.base_pos   # resume, not restart
    for entry in base_readdir(dir):
        result = d_lookup(dir_dentry, &entry.name)
        if result:
            skip = YOLO_D(result)->pinned
            dput(result)
            if skip:
                continue   # overridden by a staged entry or tombstone
        dir_emit(ctx, entry.name)
    file_info.base_pos = lower_file.f_pos   # save for next call
```

Staged entries are emitted with the correct `d_type` (DT_REG, DT_DIR,
DT_LNK) derived from `d_inode->i_mode`. The `ino` passed to `dir_emit`
is `d_inode(child)->i_ino` for all non-negative staged entries.

The merged list is built fresh on every `readdir` call — no caching.
This ensures creates, deletes, and renames between `getdents64` calls
are always visible. The staged dentry list is small, so the cost is
negligible.

**Position tracking**: the merge path must not reset the lower file's
`f_pos` to 0 on each `getdents64` call. Doing so forces the lower
filesystem (e.g. ext4 htree) to re-read and re-sort the entire
directory from scratch on every call, turning readdir into an O(n²)
operation. Instead, `yolo_file_info` stores `base_pos` (the lower
`f_pos` at the end of the previous phase-2 pass) and `dirent_off` (the
number of virtual entries counted in phase 1). On re-entry,
phase 1 is skipped once all staged entries have been emitted (`off`
starts at the saved `dirent_off`), and phase 2 resumes from `base_pos`.

## setattr / getattr / fsync

**`setattr`** (e.g., `chmod`, `chown`, `truncate`): When staging is active,
`ATTR_SIZE` is stripped — truncation is handled by the COW mechanism at
open time (O_TRUNC creates an empty inode), not by setattr. All remaining
attribute changes (mode, owner, timestamps) propagate via `notify_change` to
the lower file (staged inode if COW'd, base file otherwise). No COW is
triggered by setattr itself.

**`getattr`** (e.g., `stat`): Stats from the resolved path — the staged
inode if the file has been modified, otherwise the base file.

**`fsync`**: yolofs installs `noop_fsync` for every regular-file handle — staged
inodes are ephemeral (committed or discarded as a batch) and base files are
read-only, so durability is deferred to commit. fsync is never forwarded to the
lower file.

## Journal Format

The journal is an append-only file at `.yolofs/journal`. Each record is a
sequence of NUL-separated fields terminated by a newline.

```
S\0<path>\0<ino>\0<pre>\n        — Stage (staged content at path)
D\0<path>\0<pre>\n              — Delete
R\0<dst>\0<src>\0<src_pre>\0<dst_pre>\n   — Rename
P\0<name>\n                       — Snapshot
T\0<target_gen>\n                 — Travel
G\0<path>\0<op>\0<result>\n          — Prompted or denied access
C\0<path>\0<policy>\n             — Live explicit-policy configuration
```

Each mutation type has its own record tag and carries exactly the fields
it needs. The kernel always uses `S` for creates/COW and `R` for renames. S and
D stay separate tags — the tag carries the post-backing (`S` ⇒ staged at `<ino>`,
`D` ⇒ absent) — while R stays distinct because it carries move semantics.

Every `*pre` field is an operation-local kernel fact: the `Backing` that backed
that overlay name *immediately before* the operation. It lets `yolo review
--diff` read the previous-snapshot content in O(segment) without rebuilding the
prior tree. It is encoded with an explicit tag so userspace never infers
inode-store layout from `.yolofs/inodes/`. Pre tags are lowercase so they never
share letters with the (uppercase) record tags:

| Encoding | Backing | Meaning |
|----------|--------|---------|
| `a` | `None` | no previous content (or the kernel could not resolve it) |
| `s:<ino>` | `StagedFile(ino)` | content was a staged inode in the store |
| `b:<abs-path>` | `BasePath(abs-path)` | content was the redirect-resolved base file |

The tag is the lowercased first letter of the `Backing` variant it parses to
(`a`bsence / `s`tagedFile / `b`asePath), so the tag→variant mapping is one rule.

`<pre>` is the *exact* pre-op backing — for an already-staged file that is
`s:<ino>` (the staged inode), not the base it was COW'd from. The userspace tree
folds the first `pre` seen at each path in a review range into that path's
range-start old side.

Path namespaces: `<path>`/`<src>`/`<dst>` are overlay paths (mount-relative,
from `dentry_path_raw`), while `b:` carries a lower-filesystem absolute path
(from `d_path` on the resolved backing). The two are interchangeable strings
**only because base is always `/`** — the overlay mirrors the whole root, so an
overlay path and its base path coincide. The CLI relies on this: commit moves
`BasePath` sources by string, and review's rename suppression matches `BasePath`
ends against override-tree paths.

| Tag | Fields | Meaning |
|-----|--------|---------|
| `S` | `<path>`, `<ino>`, `<pre>` | Staged content at path (create or COW) |
| `D` | `<path>`, `<pre>` | Entry deleted |
| `R` | `<dst>`, `<src>`, `<src_pre>`, `<dst_pre>` | Rename |
| `P` | `<name>` | Snapshot marker |
| `T` | `<target_gen>` | Travel marker |
| `G` | `<path>`, `<op>`, `<result>` | Result of a prompted or statically denied access — observational |
| `C` | `<path>`, `<policy>` | Successful live explicit-policy assignment — observational |

`op` is a single letter (`r`/`w`). A G result is `d` when a static policy
denies without prompting, `y` when an ask allows, and `n` when an ask denies.
Timeout denial is `n`. G records omit the source rule path and are emitted only
for prompted or denied accesses; direct allows are not logged.

C stands for Configure. `policy` is a single letter: `q` = ask, `a` = allow,
`w` = write-ask, `r` = read-only, `d` = deny, and `u` = unset. `unset` removes
the explicit rule and restores inheritance. C records are emitted for
successful live policy assignments made by `yolo rule`, not when mounting or
remounting applies the saved configuration. Edits made while
unmounted have no live journal in which to write C.

S/D/R are state mutations and P/T are control markers. **G and C are
observational notes**: the CLI's dir-tree builder, commit, abort, and diff ignore
them, while `yolo review` and `yolo audit` surface them. G/C writes do not set
`sbi->dirty`, so note-only commands do not cause an automatic snapshot under
`YOLO_SNAPSHOT_IF_CHANGED`. G follows the reachability of the filesystem
segment in which the access occurred. C is chronological and non-branching:
travel does not restore policy, so a C remains live and undimmed even when
adjacent filesystem records become unreachable. Commit and abort clear the
journal but leave `yolofs.toml`; C is a session audit event, not a durable
policy-history store.

Review preserves every selected G and C note in journal order. It does not
deduplicate repeated accesses; `yolo audit` remains the raw view that also
shows the surrounding action and marker records.

The stage/modify distinction comes from the `S` record's `<pre>` field — `a`
reads as added, a present `s:`/`b:` backing reads as modified — so userspace
needs neither a base stat nor a rebuilt prior tree.

**Gen = position.** Markers carry no generation field on the wire — a
marker's gen *is* its index in the journal's P/T sequence. The CLI assigns
it during parse: `Journal::new` prepends a phantom `Snapshot { name:
"(initial)" }` at index 0, then each subsequent P/T record takes the next
index (marker\[i\] has gen = i). `MarkerIndex` looks up snapshots by gen via
direct indexing, and a travel's `<target_gen>` is used directly as the
target marker's index.

The kernel still keeps a runtime `sbi->gen` counter (incremented via
`atomic_inc_return()` on every snapshot/travel) — it drives re-COW (stamped
into each inode's `staging_gen`) and is returned by the SNAPSHOT/TRAVEL
ioctls — but it is no longer written into the journal. On mount the CLI
re-seeds the kernel counter from the journal's marker count (`latest_gen`)
via `RESTORE`, keeping the runtime gen and the journal position aligned.
Because the journal is append-only (never compacted) and the kernel never
skips a gen, position and runtime gen never drift.

`<path>` is the full overlay path (e.g. `/dir/file`).
`<src>` is the overlay path before the rename (R only).
`<ino>` is the staged inode ID (decimal); it is also the implicit post-backing
`StagedFile(<ino>)` of an `S` record.
`<pre>` / `<src_pre>` / `<dst_pre>` are tagged pre-op backings (`a` / `s:<ino>` /
`b:<path>`); `<dst_pre>` is `a` for a fresh destination or a pinned tombstone.

A rename moves the source's backing to the destination verbatim (the kernel
re-pins the moved dentry with its own backing), so **`<src_pre>` is also the
destination's post-rename backing**: `s:<ino>` for a staged source, `b:<path>`
for a base or redirect source. The R record needs no separate post field, and
the tree builder sets the destination's `end` from `<src_pre>` directly.

All renames — staged or redirect, file or directory — emit a single R
record. The tree builder always tombstones at the source path.

### Snapshot Segments

The CLI resolves per-snapshot deltas by iterating over segments from the
`Journal` pipeline. Each segment is resolved independently by
building a dir tree from its records. Marker\[i\] opens segment\[i\]:
segment\[i\] contains the records from marker\[i\] up to (but not
including) marker\[i+1\]. The phantom marker at index 0 opens segment 0
(pre-first-snapshot records). This is O(N) total.

A P record names a snapshot. `review` and `audit` take a positional
id/range spec (`[<id>|a..b|all]`); `parse_range` resolves it to a half-open
segment range `[start, end)` via `MarkerIndex::segment_range`, and
`Journal::live_segments_range(start, end)` yields the live filesystem segments
used to resolve staged state. Audit display additionally retains chronological
`C` records from dead segments because travel does not revert policy.

Range semantics (the spec → `[start, end)`):
- `<id>` — that snapshot's own change: the single segment it sealed
  (`prev(id)..id`).
- `<a>..<b>` — the span between two snapshots; an empty end means base (`0`)
  or the tip.
- `all` (== `..` == `0..`) — every segment, base to tip.
- (omitted) — the latest segment (vs prev); the whole session under `--each`.

Written by the kernel (`kernel_write()` per mutation). Read by the CLI
for commit/abort/review. Never read by the kernel.

## Staging Operations (Userspace)

Commit and abort are **userspace operations** — the kernel module only handles
I/O redirection. The `yolo` CLI reads the journal and applies or discards.

**Commit** (`yolo commit`):

1. Build a `Journal` from the journal records, then build a `DirTree` from all
   live segments. The tree collapses redundant operations (e.g. create-then-delete,
   overwrite chains, rename chains) into a minimal set of final-state entries.
2. Walk the `DirTree` and collect commit ops into two groups:
   - **Renames**: `BasePath(src)` redirects &rarr; two-phase save/place
     through temp paths. All sources are saved deepest-first, then placed
     at destinations in DFS order. Handles swaps and rotation cycles
     automatically.
   - **Ops**: `None` entries &rarr; `remove(base/path)`;
     `StagedFile(ino)` entries &rarr; copy `inodes/<ino>` to `base/path`.
     Interleaved in DFS order.
3. Apply in order: saves &rarr; places &rarr; ops (deletes+stages).
   Principle: readers before writers — renames read from base paths, so
   saves must complete before any destination is written.
4. If a live view exists, signal the kernel to restore the base view
   (`YOLO_IOC_RESTORE` with a serialized empty tree, `gen = 0`,
   `dirty = false`, `alloc_ino_floor = 0`, and `cow_ino_floor = 0`; no journal
   record written). The ioctl
   rejects open staging fds before the artifact is cleared.
5. Remove all files under `.yolofs/inodes/` and truncate `.yolofs/journal`.

**Abort** (`yolo abort`):

1. If nothing is staged, print "nothing to discard" and exit.
2. Prompt for confirmation: ``discard all staged changes? (`yolo review` to see them) [y/N]:``
   (`--force` skips the prompt).
3. If a live view exists, signal the kernel to restore the base view
   (`YOLO_IOC_RESTORE` with a serialized empty tree; no journal record
   written). The ioctl rejects open staging fds before the artifact is
   cleared.
4. Remove all files under `.yolofs/inodes/` and truncate `.yolofs/journal`.

**Review** (`yolo review`, `yolo review --diff`):

1. Build a `Journal` from the journal records; `parse_range` resolves the
   id/range spec to a half-open segment range `[start, end)`, skipping
   unreachable segments.
2. `Changeset::collect` makes one O(segment) pass over the range, gathering the
   observational notes and, per path, the pre-image from its *first* touch (the
   range-start version), then replays the range into one dir tree for the net
   per-path backing.
3. Summary view: classify each net change from its pre-image alone — added (no
   pre-image), modified (pre-image differs), deleted (tombstone over a
   pre-image), or renamed — one line each. No previous-tree rebuild, no base
   stat: O(segment), not O(journal).
4. `--diff` view: for each change, diff its pre-image (old content) against the
   staged `inodes/<ino>` (new content) as a git-style unified hunk; renames show
   metadata, deletes show the removed content.
5. `--each` expands the range into one stanza per relevant journal segment,
   headed by its sealing snapshot or travel marker; the unsealed tip is headed
   `working`. Dead filesystem records stay filtered, while their `C` records
   remain visible.

## Snapshot Mechanism

Snapshots are named bookmarks in the journal. They enable inspecting,
diffing, and committing staged changes at specific points in time.

**Key insight**: the flat inode store already preserves all historical file
states — old inodes are never deleted (only commit/abort removes the
entire inode store). The journal records which ino was associated
with each path at each mutation. Replaying the journal up to a snapshot
marker reconstructs the staged state at that point.

The only kernel-side change is ensuring that writes after a snapshot create
a **new** inode instead of overwriting the current one in place.
This is the re-COW mechanism.

### Creating a Snapshot

`yolo snapshot [name]` calls `ioctl(YOLO_IOC_SNAPSHOT)`. The kernel:

1. Returns `-EOPNOTSUPP` if `staging` is disabled (snapshots require staging).
2. Takes `staging_sem` write lock.
3. If `staging_fd_count > 0`, releases sem and returns `-EBUSY`.
4. Increments `sbi->gen` (atomic counter) — for re-COW stamping and the
   returned gen, not the journal.
5. Appends `P\0<name>\n` to the journal.
6. Releases `staging_sem`.
7. Returns the gen to userspace.

No staged dentries change. No caches invalidated. The write lock on
`staging_sem` ensures no open-for-write is mid-flight when the generation
is bumped (open-for-write holds at least a read lock while incrementing
`staging_fd_count`).

The name defaults to `"after <cmd>"` when auto-snapshotting via `yolo run -- <cmd>`
(e.g., `"after make build"`), or a human-readable timestamp like
`chk-20260315-043807` when run via `yolo snapshot` with no argument. Names need
not be unique; `review` and `audit` address snapshots by their numeric gen id
only (`0` is the base), so a duplicate name never makes a range ambiguous.

Auto-snapshotting after `yolo run -- <cmd>` is skipped when the command produced no
staged changes. The kernel tracks a `dirty` flag on `yolo_sb_info` that is set
on every data journal write (S/D/R) and cleared on snapshot or travel.
When the CLI passes the `YOLO_SNAPSHOT_IF_CHANGED` flag in the snapshot ioctl, the
kernel returns `gen = 0` (skipped) if the flag is clear, avoiding empty
snapshots from read-only or no-op commands.

### Re-COW on First Open-for-Write After Snapshot

The COW check is per-inode: `YOLO_I(d_inode(dentry))->staging_gen`
records the `sbi->gen` at which the current inode was staged or COW'd.
`sbi->gen` starts at 0 (the first snapshot makes it 1). Newly created files set
`staging_gen = sbi->gen` at creation time, so they are already
up-to-date and skip the COW check. Base files that have no staged
dentry (or have negative dentries) naturally trigger COW on the first
open-for-write.

At open time, the COW check in `yolo_open` (see [Open / Read / Write
Path](#open--read--write-path)) handles both base→staged COW and
staged→staged re-COW: if the backing is not `STAGED`, or has a
stale `staging_gen`, a fresh inode is created.

`yolo_do_cow` copies from the dentry's current `lower_path` — which is
the base file before any COW, or the current staged inode after one.
The same function handles both cases; no separate re-COW path.
`yolo_do_cow` also sets backing on the dentry and `staging_gen`
on the inode after a successful COW, and pins the dentry with `dget()`
if not already staged.

Because no fd spans a snapshot boundary (enforced by `staging_fd_count`),
the write and mmap paths need no COW checks — they are pure pass-throughs.

**Multiple snapshots between opens** work naturally: if N snapshots occur
without any open-for-write, the first open after them triggers one re-COW.
The generation counter collapses consecutive snapshots.

### Example Journal with Snapshots

```
S\0/src/main.rs\01\0b:/src/main.rs\n    # COW main.rs from base -> ino 1
S\0/src/lib.rs\02\0a\n                   # create lib.rs -> ino 2 (no old side)
P\0after make build\n                    # snapshot 1 (gen = position)
S\0/src/main.rs\03\0s:1\n                # re-COW main.rs -> ino 3 (pre: ino 1)
D\0/src/lib.rs\0s:2\n                    # delete lib.rs (pre: ino 2)
S\0/src/new.rs\04\0a\n                   # create new.rs -> ino 4
P\0after make test\n                     # snapshot 2
S\0/src/new.rs\05\0s:4\n                 # re-COW new.rs -> ino 5
```

State at each point:

| Snapshot         | main.rs | lib.rs    | new.rs |
|--------------------|---------|-----------|--------|
| "after make build" | ino 1   | ino 2     | --     |
| "after make test"  | ino 3   | (deleted) | ino 4  |
| current            | ino 3   | (deleted) | ino 5  |

### Example Journal with Travel

```
S\0/src/main.rs\01\0b:/src/main.rs\n    # COW main.rs from base -> ino 1
S\0/src/lib.rs\02\0a\n                   # create lib.rs -> ino 2
P\0after make build\n                    # snapshot 1
S\0/src/main.rs\03\0s:1\n                # re-COW main.rs -> ino 3
D\0/src/lib.rs\0s:2\n                    # delete lib.rs
P\0after make test\n                     # snapshot 2
T\01\n                                   # travel to snapshot 1 (runtime gen bumped to 3)
S\0/src/util.rs\04\0a\n                  # create util.rs -> ino 4
P\0after make fix\n                      # snapshot 4
```

Reachable records (after `reachable`): S(main.rs→1), S(lib.rs→2), P1, S(util.rs→4), P4
Unreachable region: S(main.rs→3), D(lib.rs), P2, T3

State at current:

| Snapshot         | main.rs | lib.rs | util.rs |
|--------------------|---------|--------|---------|
| "after make build" | ino 1   | ino 2  | --      |
| "after make fix"   | ino 1   | ino 2  | ino 4   |

### Snapshot-Aware CLI Operations

The positional id/range spec works by slicing the journal records before
resolving into segments, so the output always preserves snapshot boundaries
within the requested range.

**`yolo review`** and **`yolo audit`** share the spec `[<id>|a..b|all]`:
- `<id>` — the single segment that snapshot sealed (`prev(id)..id`).
- `<a>..<b>` — changes between two snapshots; an empty end is base (`0`) or tip.
- `all` (== `..` == `0..`) — everything from base to tip.
- omitted — the latest segment (vs prev), or the whole session under `--each`.

**`yolo travel <gen>`**: Move the mounted view to the state at the marker
(snapshot or travel) with that generation id. The journal is **append-only** —
travel appends a T record instead of truncating. T records create
unreachable records — records between the target marker and the T record that no longer reflect
current state. All CLI consumers (commit, review, audit, travel) build a
`Journal` to filter unreachable records before resolving.

The reachability algorithm: O(N) single pass to collect P/T positions,
O(R) backward walk to build reachable ranges, skip unreachable T records.

1. CLI builds a `Journal` and bounds-checks the target generation id via
   `MarkerIndex::resolve_gen()` (which accepts unreachable regions too, to
   support undo-travel).
2. CLI calls `Journal::into_tree_at(target_gen)`, which selects the live
   segments of the prefix up to the target marker via the private
   `into_live_segments_at`, handling any T records in that prefix.
3. `into_tree_at` builds the dir tree from those live segments.
4. CLI serializes the dir tree into a contiguous byte buffer (depth-first,
   children sorted by name).
5. `ioctl(YOLO_IOC_TRAVEL, { target_gen=N, tree_buf })`:
   kernel releases all pinned staged dentries (recursive `d_children`
   tree walk from `sb->s_root`, `dput()` each), shrinks dcache,
   `vmalloc`s + `copy_from_user`s the tree buffer, walks it iteratively
   with a directory stack to inject VFS dentries with new gen (via
   `d_alloc()`, set backing/pinned, `d_add()`, `dget()` to pin), appends
   `T\0<target_gen>\n`, returns new_gen.  The
   `YOLO_IOC_TRAVEL` ioctl **increments** the runtime gen (monotonically)
   instead of setting it to the target value — this avoids gen collisions.
   Injected inodes receive the new gen value in `staging_gen`. The new gen
   is not written to the journal (the T record's position is its gen); it is
   only the returned value and the inode stamp.
6. No journal truncation.
7. Orphaned inodes (from post-snapshot mutations) remain in the inode
   store — cleaned up on the next `commit` or `abort`.

After travel, future writes trigger re-COW only if a new snapshot is
taken (since gen is bumped to a fresh value by the travel ioctl). Editing
files without a new snapshot reuses the existing inodes in place.

**`yolo timeline`**: Show the snapshot/travel DAG in chronological
order, with unreachable branches dimmed. **`yolo audit`**: Show every
raw journal record (unreachable dimmed), with an optional `-- <path>` filter
to trace operations on a specific file.
