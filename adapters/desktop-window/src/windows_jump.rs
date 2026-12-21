//! Windows' jump lists and the pipe a viewer hears its tasks on (see
//! `jump_list.rs`). The lists are written on a thread of their own, in a
//! COM apartment of its own (`ICustomDestinationList`), as apps' actions
//! change; the pipe is served by another, which passes each action heard
//! to the viewer.
#![allow(unsafe_code)]

use std::{io::Write, sync::mpsc, time::Duration};

use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE},
        Storage::{
            EnhancedStorage::PKEY_Title,
            FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND, ReadFile},
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, StructuredStorage::PropVariantClear},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
                PIPE_WAIT,
            },
        },
        UI::{
            Shell::{
                Common::{IObjectArray, IObjectCollection},
                DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW,
                PropertiesSystem::IPropertyStore,
                ShellLink,
            },
            WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWMINNOACTIVE},
        },
    },
    core::{HSTRING, Interface},
};

/// The most bytes of a message on the pipe: an app id and an action.
const MAX_MESSAGE: usize = 1024;

/// A jump list written anew: the taskbar button of the windows of
/// `app_id`, and its tasks.
struct Job {
    app_id: String,
    tasks: Vec<crate::jump_list::Task>,
}

/// The thread writing jump lists.
pub(crate) struct Lists {
    jobs: mpsc::Sender<Job>,
}

impl Lists {
    /// Starts the threads: tasks start this program with `args` and an
    /// action, which the pipe named for `args` hears.
    pub(crate) fn start(ui: UnboundedSender<UiEvent>, args: Vec<String>) -> Lists {
        let (jobs, todo) = mpsc::channel::<Job>();
        let pipe = crate::jump_list::pipe_name(&args);
        let spawned = std::thread::Builder::new().name("jump lists".into()).spawn(move || {
            // SAFETY: this thread's own apartment, for the shell's objects.
            if let Err(e) = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok() {
                tracing::warn!(error = %e, "jump lists: no COM");
                return;
            }
            let (exe, cwd) = (std::env::current_exe().unwrap_or_default(), std::env::current_dir().unwrap_or_default());
            for job in todo {
                // SAFETY: COM is initialized on this thread.
                if let Err(e) = unsafe { write(&exe, &cwd, &args, &job) } {
                    tracing::warn!(app_id = %job.app_id, error = %e, "jump lists: the app's tasks weren't written");
                }
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "jump lists: no thread");
        }
        let _ = std::thread::Builder::new().name("jump list pipe".into()).spawn(move || serve(&pipe, &ui));
        Lists { jobs }
    }

    /// The jump list of `app_id`'s windows' button: `tasks` (none: none).
    pub(crate) fn set(&self, app_id: &str, tasks: Vec<crate::jump_list::Task>) {
        let _ = self.jobs.send(Job { app_id: app_id.to_string(), tasks });
    }
}

/// Writes (or, with no tasks, deletes) a jump list: each task starting
/// `exe` in `cwd` with `args` and `--action APP ACTION`.
///
/// # Safety
/// COM is initialized on this thread.
unsafe fn write(exe: &std::path::Path, cwd: &std::path::Path, args: &[String], job: &Job) -> windows::core::Result<()> {
    let Some(id) = crate::windows_taskbar::id_for(&job.app_id) else { return Ok(()) };
    let id = HSTRING::from(id);
    // SAFETY: a plain shell object, made in this apartment.
    let list: ICustomDestinationList = unsafe { CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)? };
    if job.tasks.is_empty() {
        // SAFETY: the list and id are valid; deleting none is fine.
        let _ = unsafe { list.DeleteList(&id) };
        return Ok(());
    }
    // SAFETY: as above; each call's arguments live through it.
    unsafe {
        list.SetAppID(&id)?;
        let mut slots = 0u32;
        let _removed: IObjectArray = list.BeginList(&mut slots)?;
        let tasks: IObjectCollection = CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
        for task in &job.tasks {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(exe.as_os_str()))?;
            link.SetWorkingDirectory(&HSTRING::from(cwd.as_os_str()))?;
            let mut line = args.to_vec();
            line.extend(["--action".into(), task.app_id.clone(), task.action.clone()]);
            link.SetArguments(&HSTRING::from(crate::jump_list::command_line(&line)))?;
            link.SetDescription(&HSTRING::from(task.title.as_str()))?;
            link.SetIconLocation(&HSTRING::from(exe.as_os_str()), 0)?;
            // Its console (if any) out of the way: the process hands the
            // action over and ends.
            link.SetShowCmd(SW_SHOWMINNOACTIVE)?;
            // A task is shown by its title.
            let store: IPropertyStore = link.cast()?;
            let mut title = crate::windows_taskbar::string_variant(&task.title)?;
            let set = store.SetValue(&PKEY_Title, &title).and_then(|()| store.Commit());
            let _ = PropVariantClear(&mut title);
            set?;
            tasks.AddObject(&link)?;
        }
        let tasks: IObjectArray = tasks.cast()?;
        list.AddUserTasks(&tasks)?;
        list.CommitList()?;
    }
    tracing::info!(app_id = %job.app_id, tasks = job.tasks.len(), "jump list written");
    Ok(())
}

/// Serves the pipe: each connection's message, an action, to the viewer.
fn serve(name: &str, ui: &UnboundedSender<UiEvent>) {
    let wide = HSTRING::from(name);
    // SAFETY: the name lives through the call; the defaults secure it to
    // this user (others may only read, and there's nothing to read), and
    // the first instance flag keeps another process's pipe of this name
    // from being ours.
    let pipe = unsafe {
        CreateNamedPipeW(
            &wide,
            PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            MAX_MESSAGE as u32,
            0,
            None,
        )
    };
    if pipe == INVALID_HANDLE_VALUE || pipe.is_invalid() {
        tracing::warn!(pipe = %name, "jump lists: the pipe is taken (another viewer with these arguments?): tasks reach that one");
        return;
    }
    loop {
        // SAFETY: the pipe is ours and open; one client at a time.
        let connected = unsafe { ConnectNamedPipe(pipe, None) };
        if let Err(e) = connected
            && e.code() != ERROR_PIPE_CONNECTED.to_hresult()
        {
            tracing::warn!(error = %e, "jump lists: the pipe failed");
            break;
        }
        let message = read(pipe);
        // SAFETY: as above.
        let _ = unsafe { DisconnectNamedPipe(pipe) };
        match crate::jump_list::parse(&message) {
            Some((app_id, action)) => {
                tracing::info!(%app_id, %action, "a jump list's task invoked an action");
                if ui.send(UiEvent::InvokeAction { app_id, action }).is_err() {
                    break;
                }
            }
            None => tracing::debug!("jump lists: a message that names no action"),
        }
    }
    // SAFETY: the handle is ours, closed once.
    let _ = unsafe { CloseHandle(pipe) };
}

/// What a client wrote, up to [`MAX_MESSAGE`] bytes.
fn read(pipe: HANDLE) -> String {
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    while got.len() < MAX_MESSAGE {
        let mut n = 0u32;
        // SAFETY: the buffer and count live through the call; the pipe is open.
        if unsafe { ReadFile(pipe, Some(&mut buf), Some(&mut n), None) }.is_err() || n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
    }
    String::from_utf8_lossy(&got).into_owned()
}

/// Writes `message` to the pipe `name`: whether a viewer took it.
pub(crate) fn send(name: &str, message: &str) -> bool {
    // This process was started by the person's click, so may take the
    // foreground: the viewer it hands the action to may raise the window
    // the action opens instead.
    // SAFETY: no arguments but the constant; failing changes nothing.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    for _ in 0..20 {
        match std::fs::OpenOptions::new().write(true).open(name) {
            Ok(mut pipe) => return pipe.write_all(message.as_bytes()).is_ok(),
            // No viewer serves it.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            // Busy with another task's message.
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    false
}
