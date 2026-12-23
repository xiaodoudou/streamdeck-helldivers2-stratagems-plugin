# Changelog

What changed in each version of the plugin, newest first. The versions follow [semantic versioning](https://semver.org); the headings follow [Keep a Changelog](https://keepachangelog.com). The **Unreleased** section gathers what is on `dev` and not yet released.

## [Unreleased]

## [0.7.6] - 2026-12-23

### Added

- **Three Buzzard stratagems.** Buzzard Napalm Barrage, Buzzard Mini-Nuke Strike and Buzzard Rearm are read and shown on the keys.

### Fixed

- **Long stratagem menus not being read.** With ten stratagems in the menu the game draws the rows closer together, and the plugin stopped after the first few, so the Setup keys did nothing. It now reads them all.
- **Wrong code for the Incinerator FRV on some missions.** The game can give it a different code from the usual one. The plugin now knows both.

## [0.7.5] - 2026-12-23

### Fixed

- **Stratagem Setup keys moving to the wrong stratagems during a mission.** When the HUD was hidden for more than ten seconds, the keys could come back counting a stratagem the game hands out, such as Orbital Confetti or Eagle Fly By, as one of yours, and each showed the one before it. They now keep to the loadout you chose.
- **Stratagem Setup keys off by one after the loadout screen.** An icon the plugin couldn't read there moved the ones after it up a place. It no longer does.

## [0.7.4] - 2026-12-19

### Added

- **Two new stratagems:** the DI-2 Shield Piercer and the BOM-30 Stone Burner.

### Changed

- **EAT-700 Expendable Napalm** cooldown adjustment.

### Fixed

- **Improved key responsiveness.** Thanks to @ussmarines.

## [0.7.3] - 2026-12-12

### Fixed

- **Quickplay missions: only the first few stratagems were read.** In a mission joined through quickplay, the game draws the menu rows closer together: 65.5 apart at 1440p, where other menus use 68.3 or 70. The plugin only followed rows down to about 67 apart, so it read Reinforce plus two or three rows and lost the rest. At mission start it was worse. It read Reinforce alone, decided the menu hadn't opened, and kept pressing the menu key. It now measures the row spacing on the menu itself instead of relying on the spacings it already knew, anywhere from 60 to 80 apart.

## [0.7.2] - 2026-12-11

### Changed

- **More detail in the log for bug reports.** When the plugin reads the game's own window instead of the screen, the log now says why: part of the game is off every monitor, or another program's window is over it, named by its program and window class. The line logged every ten seconds now also gives how many stratagem rows the last scan read, and at which HUD scale.

### Fixed

- **No key filled in on some PCs since 0.7.1.** 0.7.1 reads the game's own window, instead of the screen, whenever Windows reports something over the stratagem panel. On one player's PC nothing was read with 0.7.1, even with the menu open, while an older version worked, and that window reading is the likely cause. Now, when the window's picture shows no stratagems, the plugin reads the screen too; if the screen shows them, it uses the screen for the next minute.

## [0.7.1] - 2026-12-11

### Fixed

- **Nothing read when the game runs in a window that is moved, partly off the screen or covered.** The plugin read the part of the screen where the game's stratagem panel should be, so it read whatever was there instead. When the screen doesn't show that corner of the game, it now reads the game's own window instead, which costs more and is only done then; it falls back to the screen when Windows gives no picture of it.
- **Keys keeping the loadout of a lobby you left.** The stratagems read on the loadout screen stayed on the keys when you went back to the ship without starting the mission, until the next mission or the Clear key. They now go two minutes after the loadout screen was last seen, if no mission started.
- **A cooldown of over an hour on a key, at 720p.** At that size the digits of the game's timer are a few pixels wide, and a 0 could be read as an 8 or a 6: "T-01:11" became 81 minutes. A timer is now read at that size only when every digit is clear, and a time no stratagem can have is left out; the key then follows the fill on the icon, as it does whenever no timer is read.

## [0.7.0] - 2026-12-10

### Added

- **Report a bug from the plugin.** Every key's settings panel now ends with a *Report a bug* link, next to *How to use*. It opens a new issue on GitHub with your setup and the telling lines of the log already filled in, and copies the full log, so that pasting it at the end of the issue (Ctrl+V) is all that is left. The Windows account name is taken out of the paths the log holds.

### Fixed

- **The stratagem menu opening and closing by itself in a mission.** When the plugin couldn't read the menu at the start of a mission, every death camera or map check started its tries over, so the menu kept flicking open and shut during the fight. The tries now run once per mission, as intended.
- **The menu closing while you enter a code.** The plugin's own read of the menu could press the menu key while you held it, and its release closed your menu mid-code. It now reads a menu you have open as it is, and waits while you hold the menu key.
- **A key showing ready while its stratagem is on its way or cooling down.** In some missions the game draws the rows of the stratagem menu a little closer together. With the menu closed, a stratagem you just called in, or one the mission just gave you such as the Hellbomb, shows on its own under Reinforce, and in those missions the plugin looked for it a few pixels too low: the key went back to ready, or stayed empty, until the menu was opened again. It now looks at both places.
- **A stratagem lost from its key while it comes in.** With the menu closed, the progress fill the game draws over the icon of a stratagem on its way made the plugin take the icon for scenery and drop it for a few seconds. A row whose status line can be read is now kept.

## [0.6.2] - 2026-12-09

### Fixed

- **Loadout stratagems lost from the fifth row of the menu.** The rows of the stratagem menu now sit a little closer together than the plugin expected, most likely since a game update, and from the fifth row down it looked under the icons. Reinforce, SOS Beacon, Resupply and the fourth row kept working, but the rest of the loadout was never read in the mission: its keys showed the signal icon, or kept the stratagem from the loadout screen until it was used once. The plugin now follows the rows it finds, so a tighter or looser menu is read to its end.

## [0.6.1] - 2026-12-03

### Changed

- **A Stratagem Setup key can hold a single stratagem.** It took two to four; one is enough now, so a key can stand for a place in your loadout, which a mission's stratagems don't move. Such a key shows its stratagem across the whole key and works as a slot key does: it types the code and leaves the throw to you, unless *Throw after calling in* is checked.

### Fixed

- **A key calling another stratagem.** After a mission's stratagem such as the Hellbomb came into the menu, a key could show one stratagem and type the code of another, and a rescan didn't always put it right. This came with 0.6.0. A row is no longer taken for the stratagem the plugin had in its place once the menu has moved, and a key never types a code that belongs to another stratagem.
- **Stratagems dropped or left on the wrong key when the menu moves.** When the game adds a stratagem to the menu or takes one back while the menu is closed, your stratagems now move along together, each with its cooldown. Before, the first one seen took the next one's key, and that one was gone until the menu was read again.
- **A rescan that changed nothing.** The Scan key now takes every row it reads the same twice, even when another row of the menu can't be read for sure.
- **A stratagem read as its neighbour.** When the menu moved while its rows were on screen, a slot could keep the stratagem that used to sit there, because stratagems of a family look alike.

## [0.6.0] - 2026-11-29

### Added

- **Any HUD Scale and HUD Curve.** The plugin reads the game's HUD settings and follows them: HUD Scale from 0.75 to 1.25 and every HUD Curve, with a curved HUD straightened before it is read. Before, any HUD but the default left the keys on the signal icon, and every press was refused as unavailable. Without the game's settings file, a flat HUD's scale is found on screen. The Scan key's panel shows the values read, greyed out, with the game's resolution; uncheck *Read settings from the game* to set them by hand. *Icon scale* is now *HUD scale*, in the game's own units.
- **Key bindings read from the game.** The stratagem menu key, hold or tap, the four arrows and the throw are taken from the game's own key bindings, so they no longer need setting on the Scan key. Uncheck *Read settings from the game* to set them by hand.
- **No cooldown lock.** A setting, off by default: a stratagem key types its code even while the plugin shows the stratagem cooling down or unavailable, and the game decides. Nothing is thrown after such a code, and Stratagem Setup keys keep skipping what isn't ready.
- **Seconds left on cooling keys.** A key cooling down shows the seconds left in large outlined digits, from the game's own timer when it is on screen. *Show seconds left* on the Scan key turns it off.
- **A launch, a refusal and a cooldown's end on the key.** A stratagem key plays a short yellow ring when its code was typed, and pulses red inside hazard stripes when the press was refused, instead of Stream Deck's check and warning. When its cooldown ends, it flashes pale as a ring closes in.

### Changed

- **Keys turn ready a second early.** A key counts down to 1, then shows ready and sends a press for the last second of the game's timer, rather than the last 0.3 s.
- **Menus longer than 13 rows** are read whole.
- **The ship shows the signal icon.** Off the mission HUD the stratagem keys show the signal icon again, and they show their plain icons as soon as the mission HUD appears, without waiting for the menu.
- **A call-in stays grey until its cooldown starts**, then counts down.

### Fixed

- **Stratagems always unavailable** with the loadout read from the loadout screen: the keys refused every press until the menu was opened.
- **Keys seconds behind the game.** Every scan sent every key a new picture and title; Stream Deck fell up to 20 seconds behind, so a key could stay grey after the game showed it ready.
- **Barrage cooldowns missed.** A status line hidden by fire for a moment stopped the cooldown from being confirmed, and the countdown of an icon that stays covered, like a barrage's, jumped around.
- **A cooldown flipping back to active**, and a misread stratagem taking a slot whose icon was covered.
- **Presses lost with the menu already open** in toggle mode: the menu key closed it before the arrows. The plugin now closes it and opens it afresh before typing the code.
- **The signal icon racing** after the plugin stalled for a moment.

## [0.5.6] - 2026-11-05

### Fixed

- **Keys that went into cooldown too early.** A stratagem thrown by hand often dropped out of the HUD while it was still on its way, and the plugin took that for a landing: the key started its cooldown, then flipped back to active when the HUD showed it again. A stratagem now counts as landed only once the HUD has shown it inbound or impacting and its timer has run out; one that drops out before that is given 15 seconds.

## [0.5.5] - 2026-10-26

### Changed

- **Keys type the code the menu shows.** Each time the stratagem menu is open, the plugin reads the arrows of every stratagem it lists, and once it has read a code the same three times in a row, that stratagem's keys type it rather than the code the plugin ships with. A code the game changes is followed without waiting for an update; codes the plugin's list knows win over a read that is one arrow short or long.

### Fixed

- **SSSD Delivery on every objective.** The game gives it ↓↓↓↑↑ on some objectives and ↓↓↓↓↓↑↑ on others; 0.5.4 knew only the second, and the plugin before it only the first. Both are recognised now, and the key types the one the menu shows, ↓↓↓↑↑ until it has.

## [0.5.4] - 2026-10-26

### Added

- **Four more stratagems.** Eagle Fly By, Orbital Confetti, the AMW-20 Apex and the LAS-44 Nova are read and shown on the keys, with their icons taken from the game's files like the others. A mission stratagem the plugin didn't know, such as Eagle Fly By, left its slot key on the signal icon for the whole mission.

### Fixed

- **Keys the panel turned away.** The Scan key's inputs wouldn't take Home, End, Insert, Delete, Page Up or Page Down, so a menu or code key bound to one of them couldn't be matched. They are taken now, alongside the letters, digits, arrows, function keys and mouse buttons.
- **Stratagem Setup keys find your loadout past any mission stratagem.** A Setup key found your loadout by counting the menu and skipping the stratagems every mission gives. A stratagem it couldn't read, or one a mission hands out that a player could also pick, like the HMG Emplacement, stopped or shifted the count: the key showed the signal icon and refused to call anything in. It now goes by the stratagems your card showed on the loadout screen, finds the first of them in the menu, and takes the others in order after it. Without the loadout screen (the plugin started during a mission), it counts as before.
- **SSSD Delivery's code.** The game changed it to ↓↓↓↓↓↑↑; the plugin still typed the old one.

## [0.5.3] - 2026-10-18

### Changed

- **Sharp numbers on the badges.** The reinforcements left and the uses of a stratagem are read as numbers and drawn with clean digits in the game's style, instead of the captured pixels blown up, which looked blocky. A number that doesn't read clearly is still shown as captured.

### Fixed

- **Keys follow the menu when a mission adds or removes a stratagem.** When a mission handed out a stratagem, such as SEAF Artillery, which the game puts after Resupply, the keys after it were only moved along one by one, and showed old and new places mixed for a while, a wrong stratagem among them. The open menu now lays all the keys out at once, each keeping its cooldown; the same goes for a used SOS Beacon leaving the menu.

## [0.5.2] - 2026-10-13

### Changed

- **Throwing is a setting of its own.** The *Throw* input is now only the key you throw with, which Stratagem Setup keys always use; the new *Throw after calling in* checkbox decides whether the slot keys throw too. A configuration with a throw key set keeps throwing, as before.

### Added

- **Stratagem Setup keys.** A new action puts two to four of your loadout stratagems on one key: a press calls them in one after the other and throws each, skipping any that isn't ready. They are picked by their place in your loadout, so the key still finds them when a mission adds stratagems of its own to the menu. The key shows their icons side by side or in a square, each with its own cooldown. It needs the *Throw* input set on the Scan key.

### Fixed

- **"Super Destroyer Unavailable" is read as unavailable.** While the Super Destroyer is away, the game greys out every stratagem it delivers with that status line, which the plugin didn't know: the keys kept the state they had before, so a ready stratagem still looked ready.
- **Setting inputs by pressing them.** While an input's box waits, any key or mouse button pressed in the panel is taken, the left and right buttons included, and the click that sets a button no longer starts waiting again, which made the box show "press a key..." until you clicked elsewhere. The lists next to the boxes are gone: pressing does it all.

## [0.5.1] - 2026-10-13

### Fixed

- **No mission stratagems on the keys before the mission.** On the loadout screen, the keys showed the mission's own stratagems too, like the Hellbomb or the SSSD Delivery, which the game only hands out later in the mission, and that moved your four along by one key. The keys now show Reinforce, SOS Beacon, Resupply and your four; the menu read at landing adds any stratagem a mission starts with.

## [0.5.0] - 2026-10-13

### Added

- **The keys fill before the mission.** On the loadout screen, the plugin reads your card (your helldiver, with its *Mission Stratagems*) and fills the slot keys with what the stratagem menu will hold, in its order. They show as unavailable until the mission starts, follow your picks while you choose, and are checked against the menu at landing as before.

### Changed

- **A quicker look at the menu when a mission starts.** The plugin closes the menu as soon as it has read it, after about a quarter of a second instead of half a second. After the loadout screen, it opens the menu as soon as the HUD shows Reinforce and tries again every second, so the keys are ready about a second after landing.

### Fixed

- **No stray menu at landing.** When the game ignored the plugin's first press of the menu key during the landing, the plugin pressed it again to close a menu that wasn't open, which could open it for a moment instead.

## [0.4.0] - 2026-10-13

### Changed

- **New icons.** The plugin icon and the category icon are original drawings (four stratagem arrows) instead of the game's Reinforce icon, and the icons of the actions list are pure white on transparent, as the Elgato Marketplace asks.
- **The game's own icons, sharp on the keys.** The plugin now takes the stratagem icons from the game's files instead of the wiki's copies, some of which were out of date: the game has since added markers to the backpacks and the expendable weapons and redrawn a few icons. The keys show them at full size, sharper than the wiki's small pictures, and the screen is read against the same icons. The Tectonic Drill, which the game draws with an icon of its own, is no longer mixed up with the other drills.
- **The settings save themselves.** The Scan key's panel has no Save button any more: each change is saved as you make it. On/off settings are checkboxes, and a value out of range is outlined in red with the reason, while the last good value stays in effect. A *How to use* link opens the guide.

## [0.3.0] - 2026-10-11

### Changed

- **Stream Deck 7.1 or later is needed.** The plugin now declares version 3 of the Stream Deck SDK, which the Elgato Marketplace asks for, and Stream Deck 7.1 as the oldest version it supports.
- **The plugin is one file.** The stratagem list and its pictures are built into the plugin itself, so it reads no file of its own at run time, as the Marketplace's DRM protection requires.

### Fixed

- **Cooldowns on the keys match the game's.** A key could show a cooldown far from the game's: a Gunner FRV with 7:48 of 8 minutes left showed 62%, because the plugin worked out the cooldown's length from how much of the icon looked covered, and the FRV's white car and bullets look the same under the game's fill. The length now comes from a cooldown watched from its start, from one learned earlier in the session, or from the wiki, and the key counts down to the game's timer.
- **The plugin no longer restarts itself in a loop** when it cannot read its own file, which could get it disabled by Stream Deck as unstable.

## [0.2.0] - 2026-10-11

The first version.

### Added

- **Stratagem keys that follow the game.** The plugin reads the stratagem menu from the screen and shows each stratagem on a Stratagem Slot key, in menu order: Reinforce, SOS Beacon, Resupply, the four loadout stratagems, then the ones a mission hands out. It recognises every stratagem of the wiki, including the ones that share an icon (SSSD Delivery and Upload Data), which it tells apart by their arrow code.
- **Calling stratagems in from the deck.** A key press opens the stratagem menu and enters the code with your own key bindings, in hold or toggle mode, and can throw the stratagem too. Nothing is typed when the game isn't the window in front, or when the stratagem isn't ready: a press on a cooling stratagem only goes through in its last moment (0.3 s before the game's timer ends, 1.5 s when the end is estimated).
- **Cooldowns, call-ins and counters on the keys.** A key shows the game's progress fill across the whole icon: rising from the bottom while cooling down, coming down from the top while a call-in is on its way, covering it when the stratagem is unavailable. It also shows the game's counters, like the reinforcements left, even in front of a bright sky. With the menu open, the plugin reads the game's own timer (`T-01:23`) and the key turns ready exactly when it ends; with the menu closed, it counts down from the last timer it read, the length it learned in the session, or the wiki.
- **The loadout is read at mission start.** The plugin opens the stratagem menu when a mission starts, checks that it opened, and tries again every two seconds while you are still landing. It empties the slots after ten seconds back on the ship.
- **Light on the machine.** A scan reads only the column of stratagem icons, about 13 ms every 150 ms in a mission at 2560x1440.
- **A Scan key with a radar.** It shows whether the game is being read (grey: the window can't be seen, yellow: on the ship, green: in a mission), and reads the menu on demand.
- **Standby while the game is closed.** The plugin captures nothing until the game runs, the Scan key becomes a start button that launches the game through Steam, and the other keys turn grey.
- **A Clear Stratagem Slots key** that empties every slot until the next scan.
- **Settings on the Scan key**, shared by every key: the scan period, the inputs, the timings, and the game's resolution for when its window can't be measured (the panel shows the size the plugin found).

[Unreleased]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.7.6...dev
[0.7.6]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.7.5...v0.7.6
[0.7.5]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.7.4...v0.7.5
[0.7.4]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.7.3...v0.7.4
[0.7.3]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.6.2...v0.7.0
[0.6.2]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.5.6...v0.6.0
[0.5.6]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.5.5...v0.5.6
[0.5.5]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.5.4...v0.5.5
[0.5.4]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/releases/tag/v0.2.0
