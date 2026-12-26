//! A second chat beside the open one, based on Masterjoona's sidebarchat for Vencord.

use std::cell::RefCell;

use sunbird::plugin::{
   log::{
      Level,
      write,
   },
   stores::{
      Cell,
      sql,
   },
   types::Icon,
   ui::{
      Action,
      Choice,
      MenuAction,
      MenuTarget,
      add_menu_action,
      open_side_chat,
      restore_side_chat,
      style_side_chat,
      toast,
   },
};

/// The DM with a person. Phoenix keeps DMs under server 0.
const DM_SQL: &str = "SELECT k FROM channels WHERE k GLOB '00000000000000000000:*' AND \
                      json_extract(CAST(v AS TEXT), '$.type') = 1 AND CAST(json_extract(CAST(v AS \
                      TEXT), '$.recipient_ids[0]') AS TEXT) = ? LIMIT 1";

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "maxWidth",
      title = "Maximum Width (%)",
      description = "How much of the window the chat can take when you drag its edge, in percent. \
                     Setting it to more than 40% can make the main chat get cramped and things \
                     may not fit or work well.",
      min = 20.0,
      max = 60.0,
      step = 1.0,
      default = 31.0
   )]
   max_width: f64,
   #[setting(
      key = "persistSidebar",
      title = "Reopen After Restart",
      description = "Bring back the chat that was open when Discord closed",
      default = true
   )]
   persist:   bool,
   #[setting(
      key = "animate",
      title = "Animate",
      description = "Slide the chat in and out when it opens and closes",
      default = true
   )]
   animate:   bool,
}

thread_local! {
   static HELD: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
}

fn style(options: &Options) -> Result<(), String> {
   #[expect(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      reason = "clamped to 0..=100 first"
   )]
   let max_width = options.max_width.round().clamp(0.0, 100.0) as u8;
   style_side_chat(max_width, options.animate).map_err(|err| err.name().to_owned())
}

async fn dm_with(user: u64) -> Option<u64> {
   let found = sql(DM_SQL.to_owned(), vec![user.to_string()]).await.ok()?;
   let Cell::Text(key) = found.rows.first()?.first()? else {
      return None;
   };
   key.split_once(':')?.1.parse().ok()
}

struct SidebarChat;

#[sunbird_sdk::plugin(
   settings: Options,
   grants: [gateway],
   description: "Open another channel or DM as a resizable sidebar chat",
   version: "0.1.0",
   min_sunbird: "2026.12.26.0745",
   author: "Jair4x",
   platform: "windows-x86_64",
)]
impl Plugin for SidebarChat {
   async fn init() -> Result<(), String> {
      let action = MenuAction {
         row:         Choice {
            label:  "Open Sidebar Chat".to_owned(),
            icon:   Some(Icon::Mana("Chat".to_owned())),
            danger: false,
         },
         priority:    0,
         conditional: false,
         children:    vec![],
      };
      let held = [MenuTarget::Channel, MenuTarget::User]
         .into_iter()
         .map(|target| add_menu_action(0, target, &action))
         .collect::<Result<Vec<_>, _>>()
         .map_err(|err| err.name())?;
      HELD.set(held);
      let options = Options::load();
      style(&options)?;
      if options.persist {
         // Where this can't be done, the menu rows still work.
         let _ = restore_side_chat();
      }
      Ok(())
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      if let Err(err) = style(&options) {
         write(Level::Warn, &format!("sidebar chat: {err}"));
      }
   }

   async fn menu_action(_tag: u32, _child: Option<u32>, target: MenuTarget, id: u64) {
      let channel = match target {
         MenuTarget::User => dm_with(id).await,
         _ => Some(id),
      };
      let Some(channel) = channel else {
         toast("Message this person once to open your DM in the sidebar chat");
         return;
      };
      if let Err(err) = open_side_chat(channel) {
         toast(&format!("Couldn't open the sidebar chat: {}", err.name()));
      }
   }
}
