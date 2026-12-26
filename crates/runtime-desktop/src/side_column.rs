//! A column of our own at the right of the open channel, which outlives
//! switching channels.
//!
//! `MainSplit` draws the window's middle: the open channel and what Discord
//! shows beside it. Its render's element is set in a row with the column after
//! it, so Discord lays its own out in the width that is left. The gap between
//! them is the handle that resizes the column.
//!
//! The column draws a chat [`crate::side_chat`] made.

use std::{
   ffi::c_void,
   mem::MaybeUninit,
   panic::{
      self,
      AssertUnwindSafe,
   },
   ptr,
   sync::{
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU8,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::UiRefusal;

use crate::{
   gpui::{
      self,
      RawAnyElement,
      RawDiv,
      RcFnVtbl,
      W_FULL,
      gpui_px,
      push_any,
      push_div,
      style_div,
   },
   modal::Transition,
};

/// `MainSplit::render(out, view, window, cx) -> out`.
type RenderFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   *mut c_void,
   *mut c_void,
) -> *mut RawAnyElement;

/// `boxed(out, &view, &mut StyleRefinement, fresh: bool) -> out`, which clones
/// the view and takes what the style owns. A `fresh` view is the child of a
/// `Div` of that style. One that is not is cached, and laid out on its own.
type BoxFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *const AnyView,
   *mut c_void,
   bool,
) -> *mut RawAnyElement;

/// GPUI's `AnyView`: a counted entity, then its render and type name.
pub type AnyView = [usize; 7];

/// The chat in the column.
struct Kept {
   channel: u64,
   title:   String,
   /// Holds one count of the chat, which `side_chat` gives back.
   view:    AnyView,
}

/// Room for a `StyleRefinement`, 0x280 bytes on Windows 2.0.101652.
type StyleBuf = [u128; 0x40];

/// Where a drag on the handle started, and the width it started from.
#[derive(Clone, Copy)]
struct Drag {
   grab: f32,
   from: f32,
}

/// Whether the column is out, and its way there.
struct Slide {
   shown:  bool,
   motion: Option<Transition>,
   /// Whether a frame drew `motion`, whose time starts there. The redraw that
   /// begins it may come late.
   drawn:  bool,
}

impl Slide {
   const fn new() -> Self {
      Self {
         shown:  false,
         motion: None,
         drawn:  false,
      }
   }

   /// Turns the column around from wherever it is.
   fn turn(&mut self, shown: bool, now: Instant) {
      if self.shown == shown {
         return;
      }
      let target = |shown| if shown { 1.0 } else { 0.0 };
      let (from, speed) = match &self.motion {
         Some(motion) if self.drawn => {
            let (at, speed, _) = motion.sample(now);
            (at, speed)
         },
         _ => (target(self.shown), 0.0),
      };
      *self = Self {
         shown,
         motion: Some(Transition::slide(from, speed, target(shown), now)),
         drawn: false,
      };
   }

   /// How much of the column shows at `now`, from 0 to 1.
   fn step(&mut self, now: Instant) -> f32 {
      if let Some(motion) = &mut self.motion {
         if !self.drawn {
            motion.started = now;
            self.drawn = true;
         }
         let (at, _, done) = motion.sample(now);
         if !done {
            return at.clamp(0.0, 1.0);
         }
         self.motion = None;
      }
      if self.shown { 1.0 } else { 0.0 }
   }
}

/// Discord's colors for the column.
#[derive(Clone, Copy)]
struct Colors {
   text:   [f32; 4],
   muted:  [f32; 4],
   border: [f32; 4],
   /// `border` over `gap`, as around the open channel.
   edge:   [f32; 4],
   /// Behind the chat, as behind the open channel.
   chat:   [f32; 4],
   /// Behind the gap and the rounded corner.
   gap:    [f32; 4],
   /// Under the pointer on the close button.
   hover:  [f32; 4],
}

/// The width before anyone drags it.
const WIDTH_PX: f32 = 420.0;
const MIN_WIDTH_PX: f32 = 320.0;
/// The most of the window the column takes until a plugin says otherwise, in
/// percent, which leaves Discord's lists and the open channel their room.
const MAX_WIDTH: u8 = 31;
const GAP_PX: f32 = 8.0;
const RADIUS_PX: f32 = 8.0;
/// Between the column and the window's right side.
const EDGE_PX: f32 = 1.0;
/// Wide enough to hide a square corner outside a [`RADIUS_PX`] one.
const NUB_PX: f32 = 4.0;
const POSITION_ABSOLUTE: u8 = 1;
/// As tall as the open channel's own header.
const HEADER_PX: f32 = 48.0;
const PAD_PX: f32 = 16.0;
const DISPLAY_FLEX: u8 = 1;
const OVERFLOW_HIDDEN: u8 = 2;
const ALIGN_CENTER: u8 = 4;
/// `CursorStyle::ResizeLeftRight`.
const CURSOR_RESIZE: u8 = 8;
const BUTTON_PX: f32 = 28.0;
const ICON_PX: f32 = 20.0;
/// What a title starts with, and the icon Discord's own header has for it.
const KINDS: [(&str, &str); 2] = [("# ", "icons/Text.svg"), ("@ ", "icons/At.svg")];
const SWAP_ICON: &str = "icons/ArrowsLeftRight.svg";
const CLOSE_ICON: &str = "icons/XLarge.svg";
/// Holds the width between runs, in Sunbird's home.
const WIDTH_FILE: &str = "side-column.width";

static DRAG_VTBL: RcFnVtbl = RcFnVtbl::zst(drag_press as *const c_void);
static SWAP_VTBL: RcFnVtbl = RcFnVtbl::zst(swap_press as *const c_void);
static CLOSE_VTBL: RcFnVtbl = RcFnVtbl::zst(close_press as *const c_void);

static ORIGINAL: OnceLock<RenderFn> = OnceLock::new();
static BOXED: OnceLock<BoxFn> = OnceLock::new();
static MOST: AtomicU8 = AtomicU8::new(MAX_WIDTH);
static SLIDES: AtomicBool = AtomicBool::new(true);
static SLIDE: Mutex<Slide> = Mutex::new(Slide::new());
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
static DRAG: Mutex<Option<Drag>> = Mutex::new(None);
/// The width someone dragged the column to, `None` until it is read.
static WIDTH: Mutex<Option<f32>> = Mutex::new(None);

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::MAIN_SPLIT
      .get(ix)
      .and_then(|render| Ok((render, crate::located::RAIL_BOXES.get(ix)?.boxed)));
   let (render, boxed) = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("side column: {err}");
         return;
      },
   };
   // SAFETY: the locator found the function Discord boxes its views with, of
   // this signature.
   let _ = BOXED.set(unsafe { std::mem::transmute::<usize, BoxFn>(boxed) });
   // SAFETY: runs before Discord's threads, and the detour takes and passes on
   // the render's four arguments.
   if let Some(original) = unsafe {
      crate::hook::<RenderFn>(image, render, detour as *const () as usize, "side column")
   } {
      let _ = ORIGINAL.set(original);
   }
}

/// Whether the column can be drawn.
pub fn ready() -> bool {
   ORIGINAL.get().is_some()
}

fn kept() -> MutexGuard<'static, Option<Kept>> {
   KEPT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Puts `channel`'s chat in the column and shows it, returning the view it
/// replaces, whose count is the caller's to give back.
pub fn show(channel: u64, title: String, view: AnyView) -> Option<AnyView> {
   let old = kept().replace(Kept {
      channel,
      title,
      view,
   });
   set_shown(true);
   old.map(|old| old.view)
}

/// Shows the chat the column already has, `false` when it is not `channel`'s.
pub fn show_kept(channel: u64) -> bool {
   let same = kept().as_ref().is_some_and(|kept| kept.channel == channel);
   if same {
      set_shown(true);
   }
   same
}

/// The chat the column has, shown or not. The column keeps its count.
pub fn view() -> Option<AnyView> {
   kept().as_ref().map(|kept| kept.view)
}

/// The channel of the chat the column has, shown or not.
pub fn channel() -> Option<u64> {
   kept().as_ref().map(|kept| kept.channel)
}

/// Whether the column is out, or on its way.
pub fn shown() -> bool {
   slide().shown
}

fn set_shown(shown: bool) {
   {
      let mut slide = slide();
      slide.turn(shown, Instant::now());
      if !SLIDES.load(Ordering::Relaxed) {
         slide.motion = None;
      }
   }
   crate::accessories::invalidate_discord_windows();
}

fn drag() -> MutexGuard<'static, Option<Drag>> {
   DRAG.lock().unwrap_or_else(PoisonError::into_inner)
}

fn slide() -> MutexGuard<'static, Slide> {
   SLIDE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the handle is held or the column slides, for the pump that keeps
/// frames coming.
pub fn moving() -> bool {
   drag().is_some() || slide().motion.is_some()
}

fn width_file() -> Option<std::path::PathBuf> {
   phoenix_runtime::state().map(|state| state.home.join(WIDTH_FILE))
}

/// Bounds the column to `max_width` percent of the window, and sets whether it
/// slides in and out.
pub fn style(max_width: u8, slides: bool) -> Result<(), UiRefusal> {
   if !ready() {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   MOST.store(max_width.min(100), Ordering::Relaxed);
   SLIDES.store(slides, Ordering::Relaxed);
   crate::accessories::invalidate_discord_windows();
   Ok(())
}

/// `px` held inside `max_width` percent of a window `window` wide.
fn bounded(px: f32, window: Option<f32>, max_width: u8) -> f32 {
   let most = window.map_or(f32::MAX, |window| {
      (window * f32::from(max_width) / 100.0).max(MIN_WIDTH_PX)
   });
   px.clamp(MIN_WIDTH_PX, most)
}

/// The width to draw. A small window narrows the column without forgetting
/// the width it was dragged to.
fn width() -> f32 {
   let wanted = *WIDTH
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .get_or_insert_with(|| {
         width_file()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| text.trim().parse::<f32>().ok())
            .filter(|px| px.is_finite())
            .unwrap_or(WIDTH_PX)
      });
   fit(wanted)
}

/// `px` held inside what Discord's window has room for.
fn fit(px: f32) -> f32 {
   bounded(
      px,
      phoenix_ui_desktop::window_size().map(|size| size.0),
      MOST.load(Ordering::Relaxed),
   )
}

/// Advances a drag from the pointer, and ends it once let go.
fn step_drag() {
   let Some(live) = *drag() else { return };
   // A release still carries where the pointer let go.
   let pointer = phoenix_ui_desktop::pointer();
   if let Some(at) = pointer {
      // The handle is on the column's left, so moving left widens it.
      let to = fit(live.from + live.grab - at.x);
      *WIDTH.lock().unwrap_or_else(PoisonError::into_inner) = Some(to);
   }
   if pointer.is_some_and(|at| at.primary_down) {
      return;
   }
   *drag() = None;
   let px = width();
   crate::modal::page_work(move || {
      if let Some(path) = width_file()
         && let Err(err) = std::fs::write(&path, format!("{px}\n"))
      {
         log::warn!("side column: {}: {err}", path.display());
      }
   });
}

/// Read again at most once a second, since a token read copies the theme's
/// table and a drag draws every frame.
fn colors() -> Colors {
   static CACHED: Mutex<Option<(Instant, Colors)>> = Mutex::new(None);
   let mut cached = CACHED.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some((at, colors)) = *cached
      && at.elapsed() < Duration::from_secs(1)
   {
      return colors;
   }
   let token = |name, fallback| {
      crate::mana_theme::read_token(name).map_or(fallback, crate::mana_theme::color_to_argb)
   };
   let gap = token("background-base-lowest", 0xFF12_1214);
   let border = token("border-subtle", 0x1F97_979F);
   let palette = crate::markup::palette();
   let colors = Colors {
      text:   palette.text,
      muted:  palette.muted,
      border: gpui::argb_to_hsla(border),
      edge:   gpui::argb_to_hsla(over(border, gap)),
      chat:   gpui::argb_to_hsla(token("background-base-lower", 0xFF1A_1A1E)),
      gap:    gpui::argb_to_hsla(gap),
      hover:  gpui::argb_to_hsla(token("background-mod-normal", 0x2997_979F)),
   };
   *cached = Some((Instant::now(), colors));
   colors
}

/// The color of `top` laid over `under`, as opaque as `under`.
fn over(top: u32, under: u32) -> u32 {
   let alpha = top >> 24;
   let mix = |shift: u32| {
      let (top, under) = (top >> shift & 0xFF, under >> shift & 0xFF);
      ((top * alpha + under * (0xFF - alpha) + 0x7F) / 0xFF) << shift
   };
   under & 0xFF00_0000 | mix(16) | mix(8) | mix(0)
}

unsafe extern "C" fn detour(
   out: *mut RawAnyElement,
   view: *mut c_void,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut RawAnyElement {
   // SAFETY: forwards the render's own arguments.
   let ret = unsafe { (ORIGINAL.wait())(out, view, window, cx) };
   let share = slide().step(Instant::now());
   if (share > 0.0 || moving()) && !out.is_null() {
      let _ = panic::catch_unwind(AssertUnwindSafe(|| {
         step_drag();
         if share > 0.0 {
            // SAFETY: the render just wrote its whole element to `out`.
            unsafe { wrap(out, share) };
         }
         if moving() && !cx.is_null() {
            // SAFETY: `cx` is the render's live `Context<MainSplit>`, which
            // holds the `&mut App` first.
            let app = unsafe { cx.cast::<*mut c_void>().read() };
            crate::modal::schedule_next_frame(window, app);
         }
      }));
   }
   ret
}

/// Sets the element at `out` in a row before `share` of the column.
///
/// # Safety
///
/// `out` holds a finished element, which moves into the row that replaces it.
unsafe fn wrap(out: *mut RawAnyElement, share: f32) {
   // Everything is built before the element moves, so failing leaves it alone.
   let colors = colors();
   let (Some(mut row), Some(mut main), Some(corner), Some(edge), Some(column)) = (
      gpui::raw_div().and_then(gpui::flex),
      gpui::raw_div(),
      corner(&colors),
      edge(&colors),
      column(&colors, share),
   ) else {
      return;
   };
   style_div(&mut row, |s| {
      s.lengths(&s.at.size, W_FULL);
   });
   // The channel gives up the column's width, and may get narrower than its
   // longest line.
   style_div(&mut main, |s| {
      s.lengths(&s.at.size, W_FULL);
      s.length(s.at.min_size[0], gpui_px(0.0));
      s.float(s.at.flex_shrink, 1.0);
   });
   // SAFETY: the caller's finished element, which moves into `main`.
   let mut element = unsafe { ptr::read(out) };
   if !push_any(&mut main, &mut element) {
      // Not moved, so the copy left in `out` is still the only owner.
      return;
   }
   let main = push_div(push_div(main, corner), edge);
   gpui::write_any(push_div(push_div(row, main), column), out);
}

/// Rounds the open channel's top right corner. GPUI clips to square boxes, so
/// this paints the gap over what lies outside the curve.
fn corner(colors: &Colors) -> Option<RawDiv> {
   let mut curve = gpui::raw_div()?;
   style_div(&mut curve, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset, gpui_px(-NUB_PX));
      s.lengths(&s.at.border_widths, gpui_px(NUB_PX));
      s.length(s.at.corner_radii[1], gpui_px(RADIUS_PX + NUB_PX));
      s.hsla(s.at.border_color, colors.gap);
   });
   let mut clip = gpui::raw_div()?;
   style_div(&mut clip, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset[..2], gpui_px(0.0));
      s.lengths(&s.at.size, gpui_px(RADIUS_PX * 2.0));
      s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
      s.set(s.at.overflow_y, OVERFLOW_HIDDEN);
   });
   Some(push_div(clip, curve))
}

/// The line down the open channel's right side, which joins the one Discord
/// draws along its top. It lies over the channel, so it takes no room there.
fn edge(colors: &Colors) -> Option<RawDiv> {
   let mut edge = gpui::raw_div()?;
   style_div(&mut edge, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset[..3], gpui_px(0.0));
      s.length(s.at.size[0], gpui_px(RADIUS_PX * 2.0));
      s.lengths(&s.at.border_widths[..2], gpui_px(1.0));
      s.length(s.at.corner_radii[1], gpui_px(RADIUS_PX));
      s.hsla(s.at.border_color, colors.edge);
   });
   Some(edge)
}

/// The handle, then the header over the chat. A `share` under 1 cuts off its
/// right, so it slides past the window's side without being laid out anew.
fn column(colors: &Colors, share: f32) -> Option<RawDiv> {
   let width = width();
   let mut card = gpui::v_stack(0.0)?;
   style_div(&mut card, |s| {
      s.length(s.at.size[0], gpui_px(width));
      s.length(s.at.size[1], W_FULL);
      s.float(s.at.flex_shrink, 0.0);
      s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
      s.solid_background(colors.chat);
      // The bottom runs to the window's, as Discord's own panes do.
      s.lengths(&s.at.corner_radii[..2], gpui_px(RADIUS_PX));
      s.lengths(
         &[s.at.border_widths[0], s.at.border_widths[1], s.at.border_widths[3]],
         gpui_px(1.0),
      );
      s.hsla(s.at.border_color, colors.edge);
   });
   let held = kept();
   let chat = held.as_ref()?;
   let (header, mut chat) = (header(&chat.title, colors)?, element(&chat.view)?);
   drop(held);
   let mut card = push_div(card, header);
   if !push_any(&mut card, &mut chat) {
      return None;
   }
   let mut handle = gpui::raw_div()?;
   style_div(&mut handle, |s| {
      s.length(s.at.size[0], gpui_px(GAP_PX));
      s.length(s.at.size[1], W_FULL);
      s.float(s.at.flex_shrink, 0.0);
      s.set(s.at.mouse_cursor, CURSOR_RESIZE);
   });
   // The listener is zero-sized, so GPUI never reads its data pointer.
   if !crate::modal::listen_mouse_down(&mut handle, ptr::dangling_mut(), &DRAG_VTBL) {
      return None;
   }
   let mut column = gpui::flex(gpui::raw_div()?)?;
   style_div(&mut column, |s| {
      s.length(
         s.at.size[0],
         gpui_px((GAP_PX + width + EDGE_PX) * share),
      );
      s.length(s.at.size[1], W_FULL);
      s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
      s.float(s.at.flex_shrink, 0.0);
      s.length(s.at.padding[1], gpui_px(EDGE_PX));
      s.solid_background(colors.gap);
   });
   Some(push_div(push_div(column, handle), card))
}

/// The channel's name, and the buttons that swap it with the main channel and
/// hide the column.
fn header(title: &str, colors: &Colors) -> Option<RawDiv> {
   let mut row = gpui::h_row(8.0, true)?;
   style_div(&mut row, |s| {
      s.length(s.at.size[0], W_FULL);
      s.length(s.at.size[1], gpui_px(HEADER_PX));
      s.float(s.at.flex_shrink, 0.0);
      s.set(s.at.align_items, ALIGN_CENTER);
      s.lengths(&[s.at.padding[1], s.at.padding[3]], gpui_px(PAD_PX));
      s.length(s.at.border_widths[2], gpui_px(1.0));
      s.hsla(s.at.border_color, colors.border);
   });
   let mut name = gpui::h_row(8.0, false)?;
   style_div(&mut name, |s| {
      s.length(s.at.min_size[0], gpui_px(0.0));
      s.float(s.at.flex_shrink, 1.0);
      s.set(s.at.align_items, ALIGN_CENTER);
      s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
   });
   let kind = KINDS
      .iter()
      .find_map(|&(sign, icon)| Some((title.strip_prefix(sign)?, icon)));
   let text = if let Some((bare, icon)) = kind
      && let Some(mut icon) = gpui::svg_any(icon, gpui_px(ICON_PX), colors.muted)
      && push_any(&mut name, &mut icon)
   {
      bare
   } else {
      title
   };
   let name = push_div(name, gpui::text_line(text, colors.text, 16.0, Some(600.0))?);
   let mut buttons = gpui::h_row(4.0, false)?;
   style_div(&mut buttons, |s| {
      s.float(s.at.flex_shrink, 0.0);
      s.set(s.at.align_items, ALIGN_CENTER);
   });
   if crate::side_chat::swaps() {
      buttons = push_div(
         buttons,
         button("swap", SWAP_ICON, "\u{21c4}", &SWAP_VTBL, colors)?,
      );
   }
   let close = button("close", CLOSE_ICON, "\u{d7}", &CLOSE_VTBL, colors)?;
   Some(push_div(push_div(row, name), push_div(buttons, close)))
}

/// A header button drawing `icon`, or `glyph` where icons can't be drawn.
fn button(
   id: &str,
   icon: &'static str,
   glyph: &str,
   vtbl: &'static RcFnVtbl,
   colors: &Colors,
) -> Option<RawDiv> {
   let mut button = gpui::flex(gpui::raw_div()?)?;
   // First, as a hover style needs a fresh `Div`.
   gpui::hover_style(&mut button, &format!("sunbird-side-column-{id}"), |s| {
      s.solid_background(colors.hover);
   });
   style_div(&mut button, |s| {
      s.lengths(&s.at.size, gpui_px(BUTTON_PX));
      s.float(s.at.flex_shrink, 0.0);
      s.lengths(&s.at.padding, gpui_px((BUTTON_PX - ICON_PX) / 2.0));
      s.lengths(&s.at.corner_radii, gpui_px(RADIUS_PX));
   });
   gpui::pointing(&mut button);
   let mut button = match gpui::svg_any(icon, gpui_px(ICON_PX), colors.muted) {
      Some(mut icon) => push_any(&mut button, &mut icon).then_some(button)?,
      None => push_div(button, gpui::text_line(glyph, colors.muted, ICON_PX, None)?),
   };
   crate::modal::listen_mouse_down(&mut button, ptr::dangling_mut(), vtbl).then_some(button)
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn swap_press(
   _data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == crate::modal::PHASE_BUBBLE
         && crate::modal::hovered(hitbox, window)
         && let Some(channel) = channel()
      {
         crate::side_chat::swap(channel);
      }
   });
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn close_press(
   _data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == crate::modal::PHASE_BUBBLE && crate::modal::hovered(hitbox, window) {
         set_shown(false);
         crate::side_chat::rest();
      }
   });
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn drag_press(
   _data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_BUBBLE || !crate::modal::hovered(hitbox, window) {
         return;
      }
      if let Some(at) = phoenix_ui_desktop::pointer().filter(|at| at.primary_down) {
         *drag() = Some(Drag {
            grab: at.x,
            from: width(),
         });
         crate::accessories::invalidate_discord_windows();
      }
   });
}

/// `view` as an element filling what the header leaves. The chat grows into a
/// flex box, as in Discord's split view, and is as wide as its longest line
/// anywhere else.
fn element(view: &AnyView) -> Option<RawAnyElement> {
   let boxed = BOXED.get()?;
   let layout = &gpui::layout()?.style;
   let unset = gpui::unset_refinement()?;
   let mut style: StyleBuf = [0; 0x40];
   if unset.len() > size_of::<StyleBuf>() {
      return None;
   }
   let at = style.as_mut_ptr().cast::<u8>();
   let mut out = MaybeUninit::<RawAnyElement>::uninit();
   // SAFETY: `style` fits the unset style copied into it, whose fields own
   // nothing, and the box function writes the whole element.
   unsafe {
      ptr::copy_nonoverlapping(unset.as_ptr(), at, unset.len());
      let style = gpui::Style::at(at, layout);
      style.set(style.at.display, DISPLAY_FLEX);
      style.lengths(&style.at.size, W_FULL);
      style.lengths(&style.at.min_size, gpui_px(0.0));
      style.float(style.at.flex_shrink, 1.0);
      boxed(out.as_mut_ptr(), view, at.cast(), true);
      Some(out.assume_init())
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   #[expect(clippy::float_cmp, reason = "the bounds come back untouched")]
   fn width_leaves_the_window_its_room() {
      assert_eq!(bounded(100.0, None, 50), MIN_WIDTH_PX);
      assert_eq!(bounded(900.0, None, 50), 900.0);
      assert_eq!(bounded(900.0, Some(1600.0), 50), 800.0);
      // Too small for both, where the column keeps its least.
      assert_eq!(bounded(900.0, Some(600.0), 50), MIN_WIDTH_PX);
   }

   #[test]
   fn slide_turns_around_from_where_it_is() {
      let start = Instant::now();
      let at = |ms| start + Duration::from_millis(ms);
      let mut slide = Slide::new();
      assert!(slide.step(at(0)) <= 0.0);
      slide.turn(true, at(0));
      // Its first frame comes late, and still draws the start.
      assert!(slide.step(at(90)) <= 0.0);
      let half = slide.step(at(150));
      assert!(0.2 < half && half < 0.9, "{half}");
      slide.turn(false, at(150));
      assert!((slide.step(at(150)) - half).abs() < 0.001);
      assert!(slide.step(at(1000)) <= 0.0);
      assert!(slide.motion.is_none());
   }

   #[test]
   fn border_over_the_gap_is_discords() {
      assert_eq!(over(0x1F97_979F, 0xFF12_1214), 0xFF22_2225);
      assert_eq!(over(0xFF01_0203, 0xFF12_1214), 0xFF01_0203);
   }
}
