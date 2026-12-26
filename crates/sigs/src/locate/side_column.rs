//! The view sharing the window's middle between the open channel and what
//! Discord shows beside it, which a column of ours joins on the right.

use crate::{
   Found,
   index::{
      Index,
      Op,
   },
};

const MAIN_SPLIT: &[u8] = b"discord_desktop_workspace::ui::main_split::MainSplit";

/// `MainSplit::render(out: &mut AnyElement, &mut MainSplit, &mut Window, &mut
/// Context<MainSplit>) -> out`.
///
/// GPUI updates the view by its type name with a closure that renders it, so
/// the render is the one function of `ui/main_split.rs` such a closure calls.
pub fn main_split(ix: &Index<'_>) -> Found<usize> {
   let file = ix.source("ui/main_split.rs");
   let word = |at: usize| ix.image.read_usize(at);
   let mut found = Vec::new();
   for func in ix.literal(MAIN_SPLIT).iter() {
      for step in func.steps() {
         // `[drop, size, align, call_once, call_mut]`
         let Op::Addr { target: table, .. } = step.op else {
            continue;
         };
         let (Some(size), Some(align), Some(call)) =
            (word(table + 8), word(table + 16), word(table + 32))
         else {
            continue;
         };
         if size >= 0x1000 || !align.is_power_of_two() || !ix.image.is_code(call) {
            continue;
         }
         let Ok(closure) = ix.func(call) else { continue };
         found.extend(
            closure
               .calls()
               .into_iter()
               .filter(|&callee| file.iter().any(|render| render.start == callee)),
         );
      }
   }
   found.sort_unstable();
   found.dedup();
   crate::one("main split render", &found)
}
