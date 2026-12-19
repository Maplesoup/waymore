# Big selections and files (drafts 46 to 48)

Status: part 1 (draft 46, selection data in parts) built; part 2, files,
built both ways (2026-12-18): device to session (draft 47) and session to
device (draft 48), by the clipboard and by drags, on Linux's Wayland
desktops and on Windows; the web page takes files pasted or dropped into
it (device to session) and offers an app's copied files as a download
(session to device). Local VP passes the messages through unchanged
(one stream, so a transfer's pieces share it with frames, at most 8 in
flight): `toolkits.rs`'s `files_an_app_copies_reach_a_local_viewer_for_a_paste`.
Decided 2026-12-18: files' contents are carried, in bounded pieces, when
an app pastes or drops them, into a folder of the receiving side's.

## The problem

The clipboard broker (decision 27, `modules/clipboard`) keeps up to 16 MiB
of each type, but two of the four directions its data crosses were capped
far lower, at the message limits:

| direction | message | limit |
|---|---|---|
| app to host | AP `AppMessage` | 256 MiB |
| host to app | AP `HostMessage` | **1 MiB** |
| viewer to host | VP `ViewerMessage` | **1 MiB** |
| host to viewer | VP `HostMessage` | 256 MiB |

A paste past the cap (a screenshot copied on the device, say) was a
message past the limit: a protocol error that closed the viewer's or the
app's connection. Files had a second problem: a device's file list is
`text/uri-list` of the device's paths, which mean nothing in the session
(`file:///C:/Users/...` to a Linux app), and the other way about.

## Part 1: selection data in parts (draft 46)

Data too big for one message goes as parts: `ClipboardPart { request,
data }` messages, each at most [`CLIPBOARD_PART`] (256 KiB), then the
usual final message (`ClipboardData` or `ClipboardContents`) with the
rest. The receiver joins them. Only the two capped directions have it:

- **VP `ClipboardPart`, viewer to host:** a `ClipboardData` answer's
  leading parts. The viewer SDK cuts any answer bigger than a part.
- **AP `ClipboardPart`, host to app:** a `ClipboardContents` answer's
  leading parts, to apps speaking draft 46 or later; libap joins them, so
  every app on libap (the bridge, SDL, pw-winit, pw-cpal, the portal
  backend) takes up to the broker's 16 MiB. An app speaking an older
  draft is answered as before when the data fits a message, and told the
  type is missing when it doesn't (never a message past its limit).

Limits (decision 31): a request's parts together at most the broker's
16 MiB per type (more and the answer is missing); parts of at most 64
answers at once per viewer at the host, and per connection in libap
(more and the oldest is dropped, its answer missing). Parts of an answer
nobody asked for, or for a request that has been answered, are dropped.
The host cuts nothing for viewers: VP's host messages already take 256
MiB.

## Part 2: files (draft 47)

A file list's contents are carried when an app actually pastes or drops
it, pulled by the receiving side in bounded reads, and written into a
folder of its own; the app is handed that folder's paths.

- **The list.** Whoever offers files also offers
  `application/vnd.waymore.file-list`: a small record (protobuf,
  `common.FileList`) naming a transfer (a number of the offerer's) and its
  entries: each a relative path, a size and whether it's a folder. At most
  4096 entries, names of at most 4096 bytes. The offerer keeps the paths
  behind its last few transfers.
- **Reads.** The receiving side asks `FileRead { transfer, entry, offset,
  length }` (at most 256 KiB), answered `FileData { read, data }` or
  missing; a few reads in flight at once (a window), so a big file never
  holds the stream that carries input and pictures' control, and the
  transport's own flow control paces it. Pull-based, it's the same over
  QUIC, local VP and the browser's WebTransport.
- **Device to session.** When an app reads `text/uri-list` (or GNOME's
  `x-special/gnome-copied-files`) from a selection the device owns that
  has a file list, the host pulls the files into
  a transfer folder (a storage adapter; the pure transfer core decides
  what to read and when) and answers with those paths. Transfers are kept
  until the host ends, the oldest dropped past a byte budget.
- **Session to device.** The viewer pulls from the host, which reads the
  owning app's files (the app's `text/uri-list`, read by the host's
  storage adapter, never sent as paths), and hands the device's program
  its own paths: on Windows, at the paste (`CF_HDROP` written once the
  files are in), or as virtual files (`CFSTR_FILEDESCRIPTOR` and
  `CFSTR_FILECONTENTS`, pulled as Explorer reads them).
- **Who may.** Only the driving viewer's device, as for the clipboard.
  Pasting or dropping is the consent; a file list never leaves the
  session unless an app offered it to the session's selection.

### As built (device to session)

- **The core** is `modules/files` (pw-files): pure, its jobs, listings
  and reads in flight bounded by `Limits` (16 transfers, 8 GiB kept, 8
  reads of 256 KiB in flight per transfer, 16 pastes waiting on one). At
  a limit the oldest finished transfer is removed; if none has finished,
  the paste is answered missing. A second paste of the same copy is
  answered from the folder already filled (or joins the transfer still
  running). A device that leaves fails its transfers; their pastes are
  answered missing.
- **The session** routes an app's `text/uri-list` or
  `x-special/gnome-copied-files` read to it when the selection's owner is
  a viewer whose offer has the list; the broker reads the list as a party
  of its own (`Party::Host`). The answer names the top-level entries, as
  `file://` URIs (CRLF-ended; GNOME's form `copy` and a URI a line).
- **Where files go**: `$XDG_CACHE_HOME/post-wayland/transfers/<host's
  pid>/<transfer>/` (on disk, not the runtime folder's tmpfs: files may be
  big), folders 0700 and files 0600, made at a host's first transfer (a
  host whose apps never paste a device's files never touches the disk),
  when the folders of hosts no longer running are removed. `pw-host --transfers <dir>` puts them
  elsewhere, `--transfers off` turns pasting files off. The storage
  adapter is `adapters/device-file`'s `TransferDir`, which takes only
  relative paths of normal components. Not yet: a write that fails isn't
  reported back to the core, so the paste is answered with a file that's
  short.
- **The transport**: `FileData` goes on a unidirectional stream of its
  own, opened by the viewer when first needed, at a lower priority than
  the control stream (`pw_quic::BULK_PRIORITY`), so input and the
  session's messages never queue behind a file's bytes. Local VP doesn't
  offer files yet.
- **The device**: the viewer SDK's `files::Offers` keeps the last 4
  lists offered and answers reads only of what they named (top-level
  names made unique, `a (2).txt`). The desktop window adapter's
  `offered.rs` walks what's offered (folders and what's in them, links to
  folders not followed, to 4096 entries) and reads the files where they
  are. Offered from Windows' clipboard (`CF_HDROP`, files copied in
  Explorer), Windows' drags and files dragged in through winit (X11 and
  macOS). The Wayland backend's clipboard and drags don't offer them yet.
- **Tests**: the core's (with a proptest of reads always within what was
  offered and files written whole), the conformance case `clipboard_files`
  and `testkit/tests/toolkits.rs`'s
  `files_copied_on_the_device_are_pulled_into_the_session_for_a_paste` (a
  folder holding a file of 1 MiB and a note, over QUIC, to the libap
  clipboard example; the copies compared byte for byte). In the Windows
  VM: files copied as Explorer copies them (`windows-vm.sh clip files`: a
  note and a folder holding a file of 1 MiB and 7 bytes) pasted by the
  clipboard example in the session, the copies equal byte for byte; and
  drag.ps1's file dragged onto the drag example, its copy read there.

### As built (session to device, draft 48)

- **Offered.** An app's copy whose types have its paths (`text/uri-list`,
  else GNOME's) is offered to viewers with the file list first among
  them, when the session serves files (`Session::with_file_serving`;
  `pw-host`'s, unless `--transfers off`).
- **Listed.** A driving viewer's read of the list is the session's: the
  serving half of `pw-files` (`serve.rs`, pure) reads the app's paths
  through the broker as the session (its requests' high bit set, so they
  never meet the puller's), keeps only `file://` URIs on this machine
  (percent-decoded, absolute, UTF-8, to 4096), has the storage port walk
  them (`Effect::Serve`: folders and what's in them, plain files only,
  links to folders not followed), and answers with the list, kept as an
  offer (`pw_files::offers::Offers`, moved here from the SDK: the last 4).
- **Read.** The viewer's `FileRead` (now in `ViewerMessage`) is checked
  against the offer (a file it named, within its size) and read by the
  storage port, answered by `FileData` (now in `HostMessage`); a read of
  anything else is answered missing without touching the disk. Walks and
  reads run off the session's loop (the shell's blocking tasks, their
  answers back as `Event::Served`); at most 8 lists and 64 reads at once.
  A view-only device is answered missing.
- **The transport.** The host's `FileData` goes on a low-priority stream
  of its own too. On both ends a bulk stream is written by a task of its
  own (`pw_quic::Bulk`): starved by its priority, a full stream waits
  there, never in the writer that sends input or frames.
- **The device.** The viewer SDK pulls with the same `Files` core as the
  host (its "apps" the device's pastes, its one "device" the host): a
  program on the device pasting the session's paths (`Viewer::paste`, for
  every presenter's paste) gets them pulled into the device's transfers
  folder (`Viewer::set_transfers`; the presenter's `file_store`, the Linux
  viewer's root giving `adapters/device-file`'s `TransferDir` under
  `$XDG_CACHE_HOME/post-wayland/transfers/<viewer's pid>/`), then the
  paths there. The list type itself isn't offered to the desktop's
  programs.
- **Windows.** Its clipboard wants `CF_HDROP` at once or by delayed
  rendering, answered by the clipboard's owner window on that window's
  thread. So the session's paths go on it to be rendered, the clipboard
  opened for a message-only window of a thread of its own
  (`windows_render.rs`): a paste sends Windows' `WM_RENDERFORMAT` there,
  which reads the session's `text/uri-list` through the SDK (the pull
  into `%LOCALAPPDATA%\post-wayland\transfers\<pid>\`; the root given
  to `pw_files` as `/C:/...`, so its URIs are `file:///C:/...`) and
  renders the paths it's given, waiting up to 5 minutes. Only that thread
  and the program pasting wait; winit's never does. Desktop mode passes
  files' reads and stores to the window presenter (it didn't, so draft
  47's files didn't cross in desktop mode).
- **Tests**: `serve.rs`'s (paths of URI lists, the whole exchange,
  limits), the storage adapter's walk and reads, the conformance case
  `clipboard_served_files`, `toolkits.rs`'s
  `files_an_app_copies_are_pulled_onto_the_device_for_a_paste` (a folder
  holding a file of 1 MiB and a note, over QUIC) and, on headless sway
  and KWin, `coexisting.rs`'s `on_*_an_apps_copied_files_paste_on_the_desktop`:
  the libap clipboard example copying files, the reference viewer on the
  desktop, `wl-paste -t text/uri-list` given the viewer's copies, equal
  byte for byte; and in the Windows VM (`windows-vm.sh session
  "examples/clipboard @files"`, then `clip dump`): the paste's paths in the
  viewer's transfers folder, their SHA-256s the session's.
- **Drags.** An app's drag of files is offered to the driving viewer with
  the file list too (`DragStarted`'s types), and a drop's read of their
  paths pulls them as a paste does (the SDK keeps the drag's types for
  `Viewer::paste`'s `Selection::Drag`). Wayland desktops read a drop's
  data from the viewer's drag source as they paste, so nothing waits;
  Windows asks a drag's data on a window's thread in its modal loop, so
  there the files are pulled before Windows runs the drag, which starts
  once they've come (`windows_drag.rs`; `CF_HDROP` of the copies'
  paths). Seen on headless sway and KWin (`coexisting.rs`'s
  `on_*_an_apps_dragged_files_drop_on_the_desktop`: `drag.py` dragging a
  `Gdk.FileList` through the bridge onto the desktop's own GTK window,
  given the viewer's copies, equal byte for byte) and in the Windows VM
  (`session "examples/drag @files"`, dropped on `drag.ps1`'s window: the
  copies' SHA-256s the session's).
- **The web page.** A page can't put files on the device's clipboard, so
  while the session's clipboard holds files the page shows a notice
  ("Copied files", a group with a Download button). Pressing it pastes
  `text/uri-list` through the SDK, which pulls the files as for any
  device, into the page's memory (`adapters/web/src/downloads.rs`, pure:
  the store's operations kept per transfer under a root, `/transfers`,
  that's only a name; at most 2 transfers and 256 MiB, the files core's
  own limits). The answer's paths become one download: a file alone as
  itself, else one ZIP of what was named (stored, UTF-8 names, folders
  as entries of their own), handed to the browser through an
  `<a download>` of a Blob. Seen in headless Chromium
  (`web_page.rs`'s `an_apps_copied_files_are_downloaded_from_the_page`:
  the clipboard example copying a note and a folder of 300 KiB; the ZIP
  unzipped by Python, its checksums good and its files the app's byte
  for byte). Desktop mode doesn't offer it yet, and an app's dragged
  files aren't downloaded (a page's drags out carry no files).
