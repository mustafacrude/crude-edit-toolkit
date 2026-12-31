# Google Drive folder downloads: design

Approved by Mustafa on 2026-12-31. Originally asked for as a separate app, "Drive Grabber"; he chose
to put it in the toolkit.

## Why

Editors pull 50-80 GB of recordings from shared Drive folders on fast connections. The Drive website
zips and splits big folders, renames things and drops connections. They need the folder on their disk
exactly as it is in Drive: same names, same structure, no zips. They are not technical.

**Not in scope:** uploads, sync, scheduling, a server, analytics, accounts of our own.

**A failure even if it works:** a file missing without being told; a local file replaced without being
asked; a Google secret in the repo, a log or a command line.

## Approaches considered

| Way | Trade-off |
|---|---|
| Its own app | One purpose, but repeats the toolkit's installers, updater, tool pinning and screens |
| A normal toolkit module on the job queue | Least code, but the queue deletes unfinished output on cancel and is one process per job; Drive must keep every finished file |
| **Chosen: its own engine inside the toolkit, shown in the same queue** | Reuses the shell, limits, history and release; keeps Drive's rules separate |

## What the editor sees

1. Pastes a Drive folder link on Home or Download, in Simple or Pro. The Drive view opens.
2. The app reads the folder and shows its name, file count, total size, what is left to download, and
   free space. Download is blocked if what is left won't fit.
3. It lists, before starting: duplicate names and what they will be called, names changed because this
   computer doesn't allow them, Google Docs/Sheets/Slides it will skip, files whose owner has turned
   downloads off, broken shortcuts, and local files that differ from Drive.
4. For files that differ it asks once: **Keep mine** (default) or **Replace with Drive's**.
5. While it runs: overall and per-file progress, speed, time left, Cancel.
6. At the end: downloaded, skipped and failed counts, Retry failed, Open folder, Copy log.
   After a cancel or a lost connection: Resume.

Parallel files (4, 8 or 16; default 8) is under Advanced. The last destination is remembered.

## Sign-in: both kinds

- **Public folders** ("Anyone with the link"): read with a service account from the setup file. No
  sign-in.
- **Private folders:** the editor signs in with their own Google account in the system browser, scope
  `drive.readonly` only.
- Order: try the service account; if Google says the folder isn't visible to it, use the editor's
  sign-in, asking for it if there isn't one.
- Someone outside the team can use the feature by making their own Google client. The app ships with none.

**Setup file** (`.json`, made and imported in Settings): client ID, client secret and, optionally, the
service account key. It is written from exactly those fields, never by copying the config, so it cannot
hold a sign-in token. It does hold a private key, so the app says to share it only with the team.

**Storage:** an rclone config of the app's own, in rclone's encrypted format. The app writes it, because
rclone leaves a config it creates itself unencrypted even when given a password. Its password is random and kept in
Windows Credential Manager or the macOS Keychain. Sign out deletes the saved token.

## How it works

One hidden `rclone rcd` runs while the Drive view needs it, listening on 127.0.0.1 with a random user
and password. Those and the config password are passed as environment variables; Google credentials go
in request bodies. Inherited `RCLONE_*` variables are removed so the person's own rclone setup is never
used. It runs under `guard.rs`, so it dies with the app.

**Scan.** Rust calls Drive's `files.get` and `files.list` (read only) with the token rclone holds,
folder by folder, by ID, sending resource keys. rclone's own listing is not used because it ignores a
second file *or folder* with the same name.

**Plan** (pure functions, unit tested). For every item: the local name, and one of *download*, *done*,
*differs*, *skipped* with a reason.

- Same-name items, including names that differ only by case, are ordered by created time, then ID. The
  first keeps its name; the rest become `Clip (2).mp4`. That order never depends on listing order, so
  reruns agree.
- Local names follow rclone's own character replacement, so both sides agree on the path.
- *Done*: same size and same modified time, or same size and same MD5. Otherwise *differs*.
- Shortcuts are followed; broken ones and ones that loop are listed. Empty folders are created.

**Download.**

- Changed while building: **every** file is fetched by its Drive ID (rclone's `backend copyid`), not
  by one `sync/copy` with a list. One way for all files means duplicates need no special case, and
  progress and failures are known per file. The app keeps 4, 8 or 16 going at once. Checksums and
  multi-thread stay on.
- Files arrive in `_unfinished-drive-downloads` inside the folder, named by a hash of their ID. A
  complete, verified file is then moved into place by a system call that **refuses to replace**
  anything. A replacement the person agreed to is checked again first: if their copy changed since they
  agreed, it is kept.
- An old file that needs a resource key can't be fetched by ID alone, so it is asked for by name
  inside its folder.
- Never sync, move, delete, purge or dedupe. Replacing needs room for both copies.
- Cancel stops rclone, then deletes only the app's own unfinished pieces. Finished files stay. **A file that was part-way restarts from zero**:
  rclone deletes unfinished pieces and cannot resume inside a file. The app says so.
- One file over quota, blocked or gone doesn't end the run. A lost connection, a full disk or an expired
  sign-in does, because every other file would fail too.

**Errors** in plain words: no access, downloads turned off by the owner, quota exceeded, expired
sign-in, lost connection, disk full. Logs pass through a scrubber before they are written or copied.

## Files

| Path | What |
|---|---|
| `src-tauri/src/drive/link.rs` | Folder ID and resource key from any Drive folder link |
| `src-tauri/src/drive/names.rs` | Local names, duplicates, done/differs/missing |
| `src-tauri/src/drive/api.rs` | The two read-only Drive calls and the folder walk |
| `src-tauri/src/drive/rclone.rs` | Starting rclone and talking to it |
| `src-tauri/src/drive/account.rs` | Setup file, encrypted config, sign in and out |
| `src-tauri/src/drive/run.rs` | A download: progress, cancel, resume, retry |
| `src/screens/drive.tsx`, `src/screens/settings-drive.tsx` | The screens |

rclone 1.76.1 (MIT) is pinned in `tools/manifest.json` with its hash and listed in the licences.

## Tests

Unit: links (My Drive, Shared Drive, `/u/1/`, `open?id=`, resource keys, file links refused); duplicate
files and folders; case-only collisions; a suffix that is itself taken; stable order; forbidden
characters; done, differs and missing; the setup file never holding a token; the log scrubber.

End to end against a stand-in for Google on this computer, using the real rclone: a full copy, a rerun
that downloads nothing, cancel then resume, a changed local file that is left alone, a 300 MB file that
comes in pieces, and a Shared Drive folder.

By hand, with Mustafa, on a small real folder: a duplicate file, a duplicate folder, a Google Doc, a
name with `:`, an empty folder and a file over 256 MB; once public, once private.

## Limits to state in the docs

- Google lists 1 TiB of downloads a day per Google Cloud project, not enforced yet. The team shares it.
- The Mac build has never run on a real Mac.
- Unless everyone is in one Google Workspace, the Google app must be External and *published*: editors
  click through an "unverified app" page, with a lifetime cap of 100 users. Left in Testing, sign-ins
  expire after 7 days.
- README's "never overwrites a file" becomes "never overwrites a file without asking".

## Proven, and not

Proven with the real rclone against a stand-in for Google (`npm run test:drive`) and in the app on
Windows: everything under Tests except the last paragraph, plus the encrypted config opening in rclone,
sign-in asking for `drive.readonly` only, a lost connection, quota then Retry failed, a folder that won't
fit, and carrying on after the app is killed. An expired sign-in only in `npm run test:drive`.

The whole app, tests included, passes Rust's type check for the Mac (`cargo check` from Windows, with
the C libraries stubbed). It hasn't been linked, built or run there.

Mustafa tried public folders against real Google with the Windows test build on 2026-12-31: they work.

Not proven: private folders and signing in against real Google, and anything on a Mac. With a real Shared Drive, look at the
file downloads first: rclone fetches contents without `supportsAllDrives`, in its own Shared Drive mode
too, so the stand-in doesn't insist on it there.
