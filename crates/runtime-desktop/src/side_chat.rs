//! Opens a channel's chat in [`crate::side_column`].
//!
//! Discord's split view makes the chat: it builds the channel there, this keeps
//! the chat it creates, then has the split view close, which leaves the chat
//! itself alone.

use std::{
   ffi::c_void,
   mem::{
      self,
      MaybeUninit,
   },
   path::{
      Path,
      PathBuf,
   },
   ptr,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   UiRefusal,
   markup::{
      Mention,
      Names,
   },
   store,
};

use crate::side_column::AnyView;

/// `build(&mut Workspace, channel, flags, &mut Window, &mut
/// Context<Workspace>)`.
type BuildFn = unsafe extern "C" fn(*mut c_void, u64, u32, *mut c_void, *mut c_void);

/// `close(&mut Workspace, &mut Context<Workspace>)`.
type CloseFn = unsafe extern "C" fn(*mut c_void, *mut c_void);

/// `create(out: &mut Entity<ChatPaneView>, &mut App, &mut args) -> out`.
type CreateFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;

/// `view(out: &mut AnyView, &Entity<ChatPaneView>) -> out`.
type ViewFn = unsafe extern "C" fn(*mut AnyView, *const c_void) -> *mut AnyView;

/// Gives back an entity's count, `drop(&mut AnyEntity)`.
type ReleaseFn = unsafe extern "C" fn(*mut AnyView);

/// `park(&Entity<ChatPaneView>, bool, &mut App)`.
type ParkFn = unsafe extern "C" fn(*const AnyView, bool, *mut c_void);

/// `current(&Workspace, &App) -> Option<u64>`, whose 1 is `Some`. In Rust's
/// ABI, which returns the pair in registers.
type CurrentFn = unsafe fn(*const c_void, *const c_void) -> (u64, u64);

/// `call(&Workspace, accounts, &App) -> Option<u64>`, as [`CurrentFn`].
type CallFn = unsafe fn(*const c_void, *const c_void, *const c_void) -> (u64, u64);

/// `accounts(&Context<Workspace>) -> accounts`.
type AccountsFn = unsafe extern "C" fn(*const c_void) -> *const c_void;

/// `go(&mut Workspace, channel, bool, &mut Window, &mut Context<Workspace>)`.
type GoFn = unsafe extern "C" fn(*mut c_void, u64, bool, *mut c_void, *mut c_void);

/// GPUI's `update(&mut App, &entity, type name, its length, &mut closure,
/// closure vtable)`, which lends the closure the entity's state.
type UpdateFn = unsafe extern "C" fn(
   *mut c_void,
   *const c_void,
   *const u8,
   usize,
   *mut Request,
   *const Vtable,
);

type CallbackFn =
   unsafe extern "C" fn(*mut Request, *mut c_void, *const c_void, *mut c_void);

/// A `dyn FnMut` vtable, as rustc lays it out.
#[repr(C)]
struct Vtable {
   drop:      Option<unsafe extern "C" fn(*mut Request)>,
   size:      usize,
   align:     usize,
   call_once: CallbackFn,
   call_mut:  CallbackFn,
}

struct Request {
   build:   BuildFn,
   close:   CloseFn,
   job:     Job,
   window:  *mut c_void,
   context: *mut c_void,
}

struct Calls {
   build:   BuildFn,
   close:   CloseFn,
   view:    ViewFn,
   release: ReleaseFn,
   update:  UpdateFn,
}

struct MainCalls {
   current:  CurrentFn,
   call:     CallFn,
   accounts: AccountsFn,
   go:       GoFn,
}

impl MainCalls {
   /// The channel the main view shows: a call on screen, else the open one,
   /// which a call covers without closing.
   ///
   /// # Safety
   ///
   /// `workspace` is lent on the UI thread, and `context` is its live Context.
   unsafe fn shown(&self, workspace: *const c_void, context: *const c_void) -> Option<u64> {
      // SAFETY: the caller's. A Context starts with its App.
      let shown = unsafe {
         let app = context.cast::<*const c_void>().read();
         [
            (self.call)(workspace, (self.accounts)(context), app),
            (self.current)(workspace, app),
         ]
      };
      shown
         .into_iter()
         .find_map(|(some, channel)| (some == 1).then_some(channel))
   }
}

/// A chat for the column.
#[derive(Clone)]
struct Asked {
   channel: u64,
   title:   String,
}

/// What [`run_queued`] does.
enum Job {
   Open(Asked),
   /// Opens this channel, the column's, as the main one, and the main one in
   /// the column.
   Swap(u64),
   /// Parks the chat of a column that closed.
   Rest,
   /// Opens the chat of [`CHANNEL_FILE`], once the main view has a channel.
   Restore,
}

/// The four flags Discord opens a thread with, a byte each.
const FLAGS: u32 = 0x0001_0000;
/// The one among them that focuses the chat.
const FOCUS: u32 = 0x0000_0100;
/// Holds the open side chat's channel between runs, in Sunbird's home.
const CHANNEL_FILE: &str = "side-chat.channel";
/// How often a restore looks whether Discord is up.
const RETRY: Duration = Duration::from_millis(250);
/// The channel types of a DM and a group DM.
const DMS: [u16; 2] = [1, 3];
/// Only names the entity in the panic GPUI raises when it is already lent.
const WORKSPACE: &str = "discord_desktop_workspace::workspace::Workspace";

static CALLS: OnceLock<Calls> = OnceLock::new();
static CREATE: OnceLock<CreateFn> = OnceLock::new();
static MAIN: OnceLock<MainCalls> = OnceLock::new();
static PARK: OnceLock<ParkFn> = OnceLock::new();
/// Whether [`Job::Restore`] is still to do.
static RESTORING: AtomicBool = AtomicBool::new(false);
/// When a restore was last tried.
static TRIED: Mutex<Option<Instant>> = Mutex::new(None);
static ASKED: Mutex<Option<Job>> = Mutex::new(None);
/// What to keep the chat Discord creates next for, while it opens one for the
/// column.
static KEEPING: Mutex<Option<Asked>> = Mutex::new(None);
/// Whether [`ASKED`] holds one, read on every input.
static PENDING: AtomicBool = AtomicBool::new(false);
static VTABLE: Vtable = Vtable {
   drop:      None,
   size:      size_of::<Request>(),
   align:     align_of::<Request>(),
   call_once: with_workspace,
   call_mut:  with_workspace,
};

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::SIDE_CHAT
      .get(ix)
      .and_then(|chat| Ok((chat, crate::located::VIEWS.get(ix)?.update)));
   let (chat, update) = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("side chat: {err}");
         return;
      },
   };
   // SAFETY: runs before Discord's threads, and the detour takes and passes on
   // the creator's three arguments.
   let Some(original) = (unsafe {
      crate::hook::<CreateFn>(image, chat.create, create as *const () as usize, "side chat")
   }) else {
      return;
   };
   let _ = CREATE.set(original);
   // SAFETY: the locators found these functions, whose signatures the types
   // spell.
   let calls = unsafe {
      Calls {
         build: mem::transmute::<usize, BuildFn>(chat.build),
         close: mem::transmute::<usize, CloseFn>(chat.close),
         view: mem::transmute::<usize, ViewFn>(chat.view),
         release: mem::transmute::<usize, ReleaseFn>(chat.release),
         update: mem::transmute::<usize, UpdateFn>(update),
      }
   };
   let _ = CALLS.set(calls);
   match crate::located::MAIN_CHANNEL.get(ix) {
      Ok(main) => {
         // SAFETY: as above.
         let calls = unsafe {
            MainCalls {
               current: mem::transmute::<usize, CurrentFn>(main.current),
               call: mem::transmute::<usize, CallFn>(main.call),
               accounts: mem::transmute::<usize, AccountsFn>(main.accounts),
               go: mem::transmute::<usize, GoFn>(main.go),
            }
         };
         let _ = MAIN.set(calls);
      },
      Err(err) => log::warn!("side chat: {err}, so it cannot swap"),
   }
   match crate::located::PARK.get(ix) {
      Ok(park) => {
         // SAFETY: as above.
         let _ = PARK.set(unsafe { mem::transmute::<usize, ParkFn>(park) });
      },
      Err(err) => log::warn!("side chat: {err}, so sent messages don't animate"),
   }
   log::info!("side chat: ready");
}

/// Discord's creator, which also hands the column the chat it asked for.
unsafe extern "C" fn create(
   out: *mut c_void,
   app: *mut c_void,
   args: *mut c_void,
) -> *mut c_void {
   // SAFETY: forwards the creator's own arguments.
   let ret = unsafe { (CREATE.wait())(out, app, args) };
   if let Some(asked) = take(&KEEPING)
      && let Some(calls) = CALLS.get()
   {
      let mut view = MaybeUninit::<AnyView>::uninit();
      // SAFETY: the creator wrote the entity to `out`, and the conversion
      // clones it into a whole `AnyView`, which keeps the chat alive.
      let view = unsafe {
         (calls.view)(view.as_mut_ptr(), out);
         view.assume_init()
      };
      if let Some(mut old) = crate::side_column::show(asked.channel, asked.title, view) {
         // SAFETY: the column's own count of the chat it no longer draws, on
         // the UI thread. A view starts with its entity.
         unsafe { (calls.release)(&raw mut old) };
      }
   }
   ret
}

fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
   slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Asks for `channel`'s chat, which [`run_queued`] opens after the next input:
/// Discord opens a chat with its live window, which only its own calls have.
pub fn open(channel: u64) -> Result<(), UiRefusal> {
   if CALLS.get().is_none() || !crate::side_column::ready() {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   match chat(channel) {
      Ok(asked) => queue(Job::Open(asked)),
      Err(why) => {
         phoenix_ui_desktop::toast(why);
      },
   }
   Ok(())
}

/// Asks for the chat that was open when Discord last quit.
pub fn restore() -> Result<(), UiRefusal> {
   if CALLS.get().is_none() || MAIN.get().is_none() || !crate::side_column::ready() {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   if remembered().is_some() && crate::side_column::channel().is_none() {
      RESTORING.store(true, Ordering::Release);
   }
   Ok(())
}

fn channel_file() -> Option<PathBuf> {
   phoenix_runtime::state().map(|state| state.home.join(CHANNEL_FILE))
}

fn remembered() -> Option<u64> {
   std::fs::read_to_string(channel_file()?)
      .ok()?
      .trim()
      .parse()
      .ok()
}

/// Writes down the open chat for the next run, or that there is none.
fn remember(channel: Option<u64>) {
   let Some(path) = channel_file() else { return };
   let done = match channel {
      Some(channel) => std::fs::write(&path, format!("{channel}\n")),
      None if path.exists() => std::fs::remove_file(&path),
      None => Ok(()),
   };
   if let Err(err) = done {
      log::warn!("side chat: {}: {err}", path.display());
   }
}

fn queue(job: Job) {
   *ASKED.lock().unwrap_or_else(PoisonError::into_inner) = Some(job);
   PENDING.store(true, Ordering::Release);
}

/// Whether [`swap`] does anything.
pub fn swaps() -> bool {
   MAIN.get().is_some()
}

/// Asks for the column's `channel` and the main one to trade places.
pub fn swap(channel: u64) {
   queue(Job::Swap(channel));
}

/// Asks for the column's chat to rest, once the column closed.
pub fn rest() {
   queue(Job::Rest);
}

/// `channel` as a chat for the column, or why it can't be one.
fn chat(channel: u64) -> Result<Asked, &'static str> {
   let kept = phoenix_runtime::state().and_then(|state| {
      let database = store::database(&state.files_dir()).ok()?;
      Some((store::channel(&state.files_dir(), channel)?, database))
   });
   let title = match kept {
      Some((kept, database)) => {
         match kept.kind {
            4 => return Err("You can't open a category in the sidebar chat"),
            14 => return Err("You can't open a server directory in the sidebar chat"),
            15 => return Err("You can't open a forum in the sidebar chat"),
            16 => return Err("You can't open a media channel in the sidebar chat"),
            _ => title(kept, &database),
         }
      },
      None => None,
   };
   Ok(Asked {
      channel,
      title: title.unwrap_or_else(|| "Sidebar chat".to_owned()),
   })
}

/// `# general`, or a DM's `@ Ada, Grace` when nobody named it.
fn title(kept: store::Channel, database: &Path) -> Option<String> {
   let sign = if DMS.contains(&kept.kind) { '@' } else { '#' };
   let users = kept.recipients();
   if let Some(name) = kept.name.filter(|name| !name.is_empty()) {
      return Some(format!("{sign} {name}"));
   }
   let mentions = users.iter().copied().map(Mention::User).collect::<Vec<_>>();
   let names = Names::read(database, &mentions, None);
   let names = users
      .iter()
      .filter_map(|id| names.users.get(id).map(String::as_str))
      .collect::<Vec<_>>();
   (!names.is_empty()).then(|| format!("{sign} {}", names.join(", ")))
}

/// Opens or swaps the chat that was asked for.
///
/// # Safety
///
/// `window` and `app` are the live Window and App of an input dispatch on
/// GPUI's thread that lent the workspace to nobody.
pub unsafe fn run_queued(window: *mut c_void, app: *mut c_void) {
   let job = if PENDING.swap(false, Ordering::Acquire) {
      let Some(job) = take(&ASKED) else { return };
      RESTORING.store(false, Ordering::Release);
      job
   } else if RESTORING.load(Ordering::Acquire) {
      let mut tried = TRIED.lock().unwrap_or_else(PoisonError::into_inner);
      if tried.is_some_and(|at| at.elapsed() < RETRY) {
         return;
      }
      *tried = Some(Instant::now());
      Job::Restore
   } else {
      return;
   };
   let restore = matches!(job, Job::Restore);
   // SAFETY: forwards the caller's.
   unsafe { run(job, window, app) };
   if !restore {
      remember(crate::side_column::channel().filter(|_| crate::side_column::shown()));
   }
   // The split view parks every chat it closes, the column's among them, and
   // Discord skips a parked chat's list, sent messages' animation included.
   if let Some(park) = PARK.get()
      && let Some(view) = crate::side_column::view()
   {
      // SAFETY: the column holds a count of the view, which starts with its
      // entity and is lent to nobody, and the caller's App is live.
      unsafe { park(&raw const view, !crate::side_column::shown(), app) };
   }
}

/// # Safety
///
/// As [`run_queued`].
unsafe fn run(job: Job, window: *mut c_void, app: *mut c_void) {
   match &job {
      Job::Rest => return,
      Job::Open(asked) if crate::side_column::show_kept(asked.channel) => return,
      _ => {},
   }
   let Some(calls) = CALLS.get() else { return };
   // SAFETY: the caller's live App, on the UI thread.
   let Some(mut context) = (unsafe { crate::read_state::workspace(app) }) else {
      if !matches!(job, Job::Restore) {
         log::warn!("side chat: no workspace yet");
      }
      return;
   };
   // The Context is the App, then the entity it is for.
   let entity = ptr::from_ref(&context[1]).cast::<c_void>();
   let mut request = Request {
      build: calls.build,
      close: calls.close,
      job,
      window,
      context: (&raw mut context).cast(),
   };
   // SAFETY: the workspace is live and not lent. GPUI calls the closure
   // before returning, while `request` and `context` still live.
   unsafe {
      (calls.update)(
         app,
         entity,
         WORKSPACE.as_ptr(),
         WORKSPACE.len(),
         &raw mut request,
         &raw const VTABLE,
      );
   }
}

/// The closure GPUI calls with the workspace it lends.
unsafe extern "C" fn with_workspace(
   request: *mut Request,
   workspace: *mut c_void,
   _any: *const c_void,
   _app: *mut c_void,
) {
   // SAFETY: `run_queued`'s request, which outlives this call.
   let request = unsafe { &*request };
   let (asked, flags) = match &request.job {
      Job::Rest => return,
      Job::Open(asked) => (asked.clone(), FLAGS | FOCUS),
      Job::Restore => {
         let Some(main) = MAIN.get() else { return };
         // SAFETY: the lent workspace, and the App its Context starts with.
         let (some, _) =
            unsafe { (main.current)(workspace, request.context.cast::<*const c_void>().read()) };
         if some != 1 {
            return;
         }
         RESTORING.store(false, Ordering::Release);
         // Another account's cache lacks the channel, as does this one's after
         // leaving its server.
         let known = |&channel: &u64| {
            phoenix_runtime::state()
               .and_then(|state| store::channel(&state.files_dir(), channel))
               .is_some()
         };
         let Some(Ok(asked)) = remembered().filter(known).map(chat) else {
            return;
         };
         (asked, FLAGS)
      },
      Job::Swap(channel) => {
         let Some(main) = MAIN.get() else { return };
         // SAFETY: the lent workspace, with its live Context.
         let shown = unsafe { main.shown(workspace, request.context) };
         if shown == Some(*channel) {
            return;
         }
         match shown
            .ok_or("Open a channel first to swap it with the sidebar chat")
            .and_then(chat)
         {
            Ok(asked) => {
               // SAFETY: the lent workspace, with the live Window and Context.
               // Discord passes `false` for a click.
               unsafe {
                  (main.go)(workspace, *channel, false, request.window, request.context);
               }
               (asked, FLAGS)
            },
            Err(why) => {
               phoenix_ui_desktop::toast(why);
               return;
            },
         }
      },
   };
   let channel = asked.channel;
   *KEEPING.lock().unwrap_or_else(PoisonError::into_inner) = Some(asked);
   // SAFETY: the lent workspace, with the live Window and Context.
   unsafe {
      (request.build)(
         workspace,
         channel,
         flags,
         request.window,
         request.context,
      );
   }
   if take(&KEEPING).is_some() {
      log::warn!("side chat: Discord made no chat for {channel}");
      if !matches!(request.job, Job::Restore) {
         phoenix_ui_desktop::toast("Discord can't open this chat on the side right now");
      }
      return;
   }
   // SAFETY: as above. The column's view keeps the chat the split view lets go.
   unsafe { (request.close)(workspace, request.context) };
}
