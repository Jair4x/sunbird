//! Discord's own split view, which opens a thread's chat beside the open
//! channel and takes any channel's id.

use crate::{
   Found,
   index::{
      Func,
      Funcs,
      Index,
      Op,
      Value,
   },
   locate::stack_arity,
};

/// The channel types the split view treats apart: voice and stage channels.
const VOICE: [u64; 2] = [2, 13];

/// The opener's `(&mut Workspace, channel, bool, u8, &mut Window, &mut
/// Context<Workspace>)`.
const OPEN_ARGS: usize = 6;
/// The builder's, which takes the flags as one.
const BUILD_ARGS: usize = 5;
/// The channel opener's.
const GO_ARGS: usize = 5;

/// Forums, media channels and the directory, which the channel opener shows
/// their own page for.
const PAGES: [u64; 3] = [14, 15, 16];

const ROUTE: &[u8] = b"discord_desktop_workspace::models::RouteModel";

const FILE: &str = "chat/thread_pane.rs";

const PANE: &[u8] = b"discord_desktop_chat::chat::pane::ChatPaneView";

/// The longest `Entity<ChatPaneView>` to `AnyView` conversion.
const CONVERSION: usize = 0x60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SideChat {
   /// `build(&mut Workspace, channel, flags: [u8; 4], &mut Window, &mut
   /// Context<Workspace>)`, which opens the split view on any channel. The
   /// opener refuses the one already open.
   pub build:   usize,
   /// `close(&mut Workspace, &mut Context<Workspace>)`, which saves the
   /// chat's draft and empties the split view.
   pub close:   usize,
   /// `create(out: &mut Entity<ChatPaneView>, &mut App, &mut args) -> out`,
   /// which `build` makes every chat with.
   pub create:  usize,
   /// `view(out: &mut AnyView, &Entity<ChatPaneView>) -> out`, which clones
   /// the entity.
   pub view:    usize,
   /// `release(&mut AnyEntity)`, which gives back a count of an entity.
   pub release: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MainChannel {
   /// `current(&Workspace, &App) -> Option<u64>`, in Rust's ABI. A call on
   /// screen leaves this the channel from before.
   pub current:  usize,
   /// `call(&Workspace, accounts, &App) -> Option<u64>`, in Rust's ABI, the
   /// voice channel or DM whose call is on screen.
   pub call:     usize,
   /// `accounts(&Context<Workspace>) -> accounts`, as `call` takes them.
   pub accounts: usize,
   /// `go(&mut Workspace, channel, bool, &mut Window, &mut
   /// Context<Workspace>)`, which opens a channel as a click on it does.
   pub go:       usize,
}

/// Finds what reads and changes the main channel.
///
/// The split view's opener compares its channel with `current`, the only
/// reader of the route it calls, and starts by reading the accounts. `call`
/// is alone in `regions.rs` in calling `current`, and `go` in
/// `nav/nav_core.rs` in comparing a channel's type with all of [`PAGES`].
pub fn main_channel(ix: &Index<'_>) -> Found<MainChannel> {
   let calls = opener(ix)?.calls();
   let current = ix
      .literal(ROUTE)
      .filter(|func| calls.contains(&func.start))
      .one("main channel reader")?;
   let call = ix
      .source("src/regions.rs")
      .filter(|func| func.calls().contains(&current.start))
      .one("call on screen reader")?;
   let go = ix
      .source("nav/nav_core.rs")
      .filter(|func| compares(func, &PAGES))
      .one("channel opener")?;
   if let Some(arity) = stack_arity(ix, &go)
      && arity != GO_ARGS
   {
      return Err(format!("channel opener takes {arity} arguments"));
   }
   let accounts = calls
      .first()
      .copied()
      .filter(|accounts| go.calls().contains(accounts))
      .ok_or("the side chat opener reads no accounts first")?;
   Ok(MainChannel {
      current: current.start,
      call: call.start,
      accounts,
      go: go.start,
   })
}

/// What opens the split view on a thread, the one function of [`FILE`] that
/// compares with both [`VOICE`] types and calls another of that file. The pane
/// header's render does too since Windows 2.0.101989, and is only in a vtable.
fn opener<'ix>(ix: &'ix Index<'_>) -> Found<Func<'ix>> {
   let file = ix.source(FILE);
   let opener = ix
      .source(FILE)
      .filter(|func| {
         compares(func, &VOICE) && !within(&file, func).is_empty() && !func.callers().is_empty()
      })
      .one("side chat opener")?;
   if let Some(arity) = stack_arity(ix, &opener)
      && arity != OPEN_ARGS
   {
      return Err(format!("side chat opener takes {arity} arguments"));
   }
   Ok(opener)
}

/// The functions of `file` that `func` calls.
fn within<'ix>(file: &Funcs<'ix>, func: &Func<'_>) -> Vec<Func<'ix>> {
   let calls = func.calls();
   file
      .iter()
      .filter(|other| calls.contains(&other.start))
      .copied()
      .collect()
}

/// Finds `park(&Entity<ChatPaneView>, bool, &mut App)`.
///
/// Discord parks a chat it puts away, and skips its list until it is woken. It
/// lends the chat to a closure, the one caller of the function of
/// `chat/pane.rs` that stores its argument's byte in the chat first of all.
pub fn park(ix: &Index<'_>) -> Found<usize> {
   let setter = ix
      .source("chat/pane.rs")
      .filter(|func| {
         let steps = func.steps();
         let first = steps
            .iter()
            .take_while(|step| !matches!(step.op, Op::Call(_)))
            .any(|step| {
               matches!(step.op, Op::Store {
                  value: Value::Reg(_),
                  size: 1,
                  offset,
                  ..
               } if offset > 0)
            });
         first && lent_by(ix, func).is_some()
      })
      .one("chat parker")?;
   let vtable = lent_by(ix, &setter).ok_or("the chat parker's closure has no vtable")?;
   let park = ix.loaders(vtable..vtable + 1).one("chat parking")?;
   if !ix.literal(PANE).iter().any(|func| func.start == park.start) {
      return Err("the chat parking lends no chat".to_owned());
   }
   Ok(park.start)
}

/// The vtable of the closure that alone calls `func`, a `dyn FnMut` of a
/// drop, a size and an alignment before the closure twice.
fn lent_by(ix: &Index<'_>, func: &Func<'_>) -> Option<usize> {
   let callers = func.callers();
   let mut callers = callers.iter();
   let (Some(closure), None) = (callers.next(), callers.next()) else {
      return None;
   };
   if closure.callers().iter().next().is_some() {
      return None;
   }
   let mut slots = ix
      .image
      .pointers_to(closure.start)
      .into_iter()
      .collect::<Vec<_>>();
   slots.sort_unstable();
   match slots[..] {
      [once, again] if again == once + 8 => Some(once - 24),
      _ => None,
   }
}

/// Whether `func` compares something with each of `kinds`.
fn compares(func: &Func<'_>, kinds: &[u64]) -> bool {
   let steps = func.steps();
   kinds.iter().all(|&kind| {
      steps
         .iter()
         .any(|step| matches!(step.op, Op::Cmp { value, .. } if value == kind))
   })
}

/// Finds them all from `chat/thread_pane.rs`.
///
/// The opener and `close` compare a channel's type with both [`VOICE`] types,
/// and only the opener calls a function of that file: `build`, alone in
/// calling `create`.
pub fn side_chat(ix: &Index<'_>) -> Found<SideChat> {
   let file = ix.source(FILE);
   let opener = opener(ix)?;
   let close = ix
      .source(FILE)
      .filter(|func| {
         compares(func, &VOICE) && within(&file, func).is_empty() && !func.callers().is_empty()
      })
      .one("side chat closer")?
      .start;

   let creators = within(&file, &opener)
      .iter()
      .flat_map(|builder| {
         within(&file, builder)
            .into_iter()
            .filter(|func| {
               let callers = func.callers();
               callers.len() == 1 && callers.iter().all(|caller| caller.start == builder.start)
            })
            .map(|func| (builder.start, func.start))
            .collect::<Vec<_>>()
      })
      .collect::<Vec<_>>();
   let [(build, create)] = creators[..] else {
      return Err(format!("{} side chat creators", creators.len()));
   };
   if let Some(arity) = stack_arity(ix, &ix.func(build)?)
      && arity != BUILD_ARGS
   {
      return Err(format!("side chat builder takes {arity} arguments"));
   }
   if let Some(arity) = stack_arity(ix, &ix.func(create)?) {
      return Err(format!("side chat creator takes {arity} arguments"));
   }
   let (view, release) = view(ix)?;
   Ok(SideChat {
      build,
      close,
      create,
      view,
      release,
   })
}

/// The conversion and the release. The conversion stores the view's render and
/// type name after the entity it clones. The render names the type too, and
/// clones the entity, updates it, then releases its clone.
fn view(ix: &Index<'_>) -> Found<(usize, usize)> {
   let named = ix.literal(PANE);
   let mut found = Vec::new();
   for func in named.iter() {
      let [clone] = func.calls()[..] else { continue };
      if func.size() >= CONVERSION {
         continue;
      }
      let render = func.steps().iter().find_map(|step| match step.op {
         Op::Addr { target, .. } => named.iter().find(|render| render.start == target),
         _ => None,
      });
      if let Some(render) = render
         && let [cloned, _update, release, ..] = render.calls()[..]
         && cloned == clone
      {
         found.push((func.start, release));
      }
   }
   match found[..] {
      [found] => Ok(found),
      _ => Err(format!("{} chat pane views", found.len())),
   }
}
