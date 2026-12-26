use plugin_harness::scenario;

scenario!(opens_the_channel_the_menu_is_on, |app| {
   let rows = app.channel_actions();
   let [row] = rows.as_slice() else {
      panic!("{} channel menu rows", rows.len());
   };
   assert_eq!(row.label(), "Open Sidebar Chat");
   let channel = app.server().channel();
   row.press(channel);
   assert_eq!(app.side_chat(), Some(channel.id()));
});

scenario!(opens_the_dm_with_the_person_the_menu_is_on, |app| {
   let rows = app.user_actions();
   let [row] = rows.as_slice() else {
      panic!("{} person menu rows", rows.len());
   };
   let [friend, stranger] = [app.user(), app.user()];
   let dm = app.dm_with(friend);
   row.press(stranger);
   assert_eq!(app.side_chat(), None);
   row.press(friend);
   assert_eq!(app.side_chat(), Some(dm.id()));
});

scenario!(takes_its_look_from_the_settings, |app| {
   assert_eq!(app.side_chat_style(), Some((31, true)));
   app.setting("maxWidth").number(45.0);
   app.setting("animate").switch(false);
   assert_eq!(app.side_chat_style(), Some((45, false)));
});
