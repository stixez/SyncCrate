import type { Page } from "./types";

/**
 * The in-app guide (Guide page). Plain strings with **bold** and `code`;
 * button names match the UI, so rename them here when a button changes.
 */
export interface GuideSection {
  id: string;
  title: string;
  /** One line under the title. */
  summary: string;
  steps: string[];
  tip?: string;
  /** Extra words the search should match. */
  keywords?: string;
  /** "Take me there". Game pages open the active game. */
  go?: { label: string; page: Page };
  /** Registry ids this section is about: the Guide's home suggests it while one is the active game. */
  games?: string[];
}

export interface GuideGroup {
  id: string;
  title: string;
  sections: GuideSection[];
}

export const GUIDE: GuideGroup[] = [
  {
    id: "start",
    title: "Start here",
    sections: [
      {
        id: "first-sync",
        title: "Your first sync",
        summary: "Get everyone on the same mods in four steps.",
        steps: [
          "Add your game with **Add Game** in the sidebar. Its folder is found automatically, or set it in **Settings → Games**.",
          "One friend opens the game's Dashboard in SyncCrate and clicks **Start Hosting**.",
          "Everyone else joins: pick the host under **Scan for Hosts** (same network), or paste the host's join code (anywhere).",
          "Click **Compare & Sync**, check the plan, then **Sync Now**.",
        ],
        tip: "Nothing changes on your PC until you confirm the plan.",
        keywords: "host join start begin setup",
        go: { label: "Open the Dashboard", page: "dashboard" },
      },
      {
        id: "lan",
        title: "Play on the same network",
        summary: "LAN parties: fast, and no internet needed.",
        steps: [
          "The host clicks **Start Hosting**.",
          "Friends click **Scan for Hosts** and pick the host. SyncCrate tries every address the host has.",
          "Host not showing up? Paste the join code instead, or use **Connect by IP**.",
          "**Party mode** (on by default, the switch in the host's **Who's connected** panel): friends who already have a file pass it on to the others, so the host isn't the only one sending, and up to 16 friends can join. Every file is still checked against the host's copy.",
          "**Who's connected** shows everyone in the room and how far their sync is, on the host's PC and on every friend's.",
        ],
        tip: "Run the host on wired Ethernet and click **Fix Windows Firewall** on the host before people arrive. With Party mode on, everyone can sync at once.",
        keywords: "lan party local wifi ethernet discovery room party mode progress swarm",
        go: { label: "Open the Dashboard", page: "dashboard" },
      },
      {
        id: "internet",
        title: "Play over the internet",
        summary: "Friends somewhere else join with one code. No VPN or port forwarding.",
        steps: [
          "The host shares the `SC-…` join code from their Dashboard, or sends **Copy invite link**.",
          "Friends paste the code or the link into the join box (or click the link: it opens SyncCrate with the code filled in).",
          "SyncCrate connects directly when it can, otherwise through an encrypted relay that can't read your files.",
        ],
        tip: "The code (and its PIN) stays the same between sessions, so friends can use **Reconnect**. Posted it somewhere public? Click **New PIN** while hosting.",
        keywords: "online remote code relay invite link pin",
        go: { label: "Open the Dashboard", page: "dashboard" },
      },
    ],
  },
  {
    id: "sync",
    title: "Syncing",
    sections: [
      {
        id: "plan",
        title: "Review what a sync changes",
        summary: "The plan shows every file before anything happens.",
        steps: [
          "After **Compare & Sync**, the plan lists what will be downloaded, sent, deleted, and any conflicts.",
          "Untick a file to leave it out, or add exclude patterns in Settings (`*.ts4script`, `Mods/WickedWhims/*`, or just a file name).",
          "For a conflict, choose: keep yours, use theirs, keep both, or keep newer.",
        ],
        tip: "Cancel any time. A cancelled or dropped sync picks up where it stopped when you compare again.",
        keywords: "exclude conflict cancel resume pattern",
      },
      {
        id: "stay",
        title: "Stay in sync automatically",
        summary: "Get the host's new mods without clicking anything.",
        steps: [
          "While connected, turn on **Stay in sync** on the Dashboard.",
          "Every minute SyncCrate pulls files the host added.",
          "It only ever adds files: anything that would replace or delete one of yours, and script mods, still wait for you to review.",
        ],
        tip: "It pauses while the game is running.",
        keywords: "automatic auto pull background",
        go: { label: "Open the Dashboard", page: "dashboard" },
      },
      {
        id: "save-folders",
        title: "Saves outside the game folder",
        summary: "Saves in Documents, AppData or your Steam account's folder sync too.",
        steps: [
          "Many games keep saves in your user folder, not next to the mods: Valheim, Stardew Valley, RimWorld, Skyrim, Fallout, Cyberpunk 2077 and more. SyncCrate finds those folders and syncs them with the mods.",
          "Start the game once on each PC first, so the folder exists. Until then the mods still sync, and SyncCrate says which folder is missing.",
          "Satisfactory, V Rising and Abiotic Factor keep saves in a folder named after your Steam (or Epic) account. The host's saves go into your own account's folder, where your game looks for them. On a PC several people use, that's the account signed in to Steam.",
          "**Settings → Games** shows where each folder is. Click **Browse** to pick another one.",
        ],
        tip: "On Linux, Windows games played through Proton are found inside the game's Proton prefix.",
        keywords: "saves documents appdata appdata steam account cloud satisfactory v rising abiotic factor valheim stardew proton linux folder not found",
        go: { label: "Open Settings", page: "settings" },
      },
    ],
  },
  {
    id: "safety",
    title: "Safety net",
    sections: [
      {
        id: "undo",
        title: "Undo a sync",
        summary: "Put your files back exactly as they were.",
        steps: [
          "Right after a sync, click **Undo** in the message that appears, or **Undo last sync** on the Dashboard (also on the Backups page).",
          "Replaced files come back identical, and files the sync added are removed.",
          "Anything you changed since the sync is left alone and reported.",
        ],
        tip: "Only the most recent sync per game can be undone.",
        keywords: "revert rollback restore mistake",
        go: { label: "Open Backups", page: "backups" },
      },
      {
        id: "history",
        title: "Get an old version of a file back",
        summary: "File history keeps what a sync replaced or deleted.",
        steps: [
          "Open a mod on the Content page to see its earlier versions (\"replaced by a sync from Alex, Friday 21:40\").",
          "For deleted files, go to **Backups → File history**.",
          "Restore just that one file. The version it replaces is kept too, so you can change your mind.",
        ],
        tip: "Versions are kept for 180 days (up to 10 per file). You can turn file history off in Settings.",
        keywords: "version previous deleted restore file history",
        go: { label: "Open Backups", page: "backups" },
      },
      {
        id: "backups",
        title: "Backups",
        summary: "Full snapshots of your game's folders, stored efficiently.",
        steps: [
          "On the Backups page, click **Create Backup**.",
          "In Settings, turn on scheduled backups (every 1–24 hours) or **Back up before sync**.",
          "Restore any backup. SyncCrate makes a safety backup first and keeps file dates.",
        ],
        tip: "Unchanged files are stored once and shared between backups, so extra backups cost almost nothing.",
        keywords: "snapshot schedule restore safety",
        go: { label: "Open Backups", page: "backups" },
      },
    ],
  },
  {
    id: "share",
    title: "Share and play together",
    sections: [
      {
        id: "modpacks",
        title: "Share a modpack",
        summary: "Send your exact setup as a tiny file.",
        steps: [
          "On the Modpacks page, **Build Pack** exports a `.scpack` list of your files (no file contents).",
          "A friend imports it (double-click, drag and drop, or a link) and sees what's missing or different.",
          "Connected to you, they click **Get Missing Files**. **Apply Pack Exactly** makes their game load only the pack's mods, and **Revert** undoes that.",
        ],
        keywords: "scpack pack export import setup",
        go: { label: "Open Modpacks", page: "modpacks" },
      },
      {
        id: "profiles",
        title: "Save and compare loadouts",
        summary: "Snapshot a setup to check against later.",
        steps: [
          "On the Profiles page, **Create New Profile**, name it and **Save Profile**.",
          "**Compare** shows which mods match, are missing or changed since.",
          "**Apply this loadout** (after Compare) opens it on the Modpacks page: get missing files from a friend, or **Apply Pack Exactly** to load only its mods.",
          "Export a profile as a `.synccrate-profile` file to share it.",
        ],
        keywords: "loadout snapshot profile compare",
        go: { label: "Open Profiles", page: "profiles" },
      },
      {
        id: "crews",
        title: "Crews",
        summary: "Remember your group, its games and its mod set.",
        steps: [
          "On the Crews page, start a crew and send **Copy invite** to your friends.",
          "Whoever hosts can publish their setup as the crew set. Members get it the next time they connect.",
          "The Crews page shows how many files you're behind. **Catch Up** gets you there.",
          "After you've synced with someone once, **Reconnect** reaches them without a code (over the internet).",
        ],
        tip: "Crews live on your PCs only. Being in a crew never gets anyone past the PIN.",
        keywords: "group friends crew set invite",
        go: { label: "Open Crews", page: "crews" },
      },
      {
        id: "handoff",
        title: "Take turns on a save",
        summary: "Hand a shared save around your crew, so nobody plays an old copy.",
        steps: [
          "You need a crew first: on the **Crews** page, under **Start a crew**, click **Create**. Then on the Dashboard, under **Shared saves**, pick a save and click **Share**. From now on it only moves when someone takes it or gives it back, never in a normal sync.",
          "Join your host through the crew (**Crews**, then **Join**). If they have the save and aren't playing, click **Take it**: their copy replaces yours.",
          "Mark **I'm playing** so the others wait. When you're done, click **Give to** your host: your copy replaces theirs.",
          "Two friends hand a save over through whoever hosts: one gives it to the host, the other takes it.",
          "Works for The Sims 3 and 4, Valheim, Minecraft Java, Terraria, Stardew Valley, RimWorld, Factorio, Cities: Skylines, Project Zomboid, Satisfactory, V Rising and Abiotic Factor. A Satisfactory factory's autosaves move with it, and its blueprints sync as usual.",
        ],
        tip: "Close the game before taking or giving a save. The old copy is kept in File history either way.",
        keywords: "save handoff turns rotate legacy world share check out check in satisfactory factory v rising abiotic factor host",
        go: { label: "Open the Dashboard", page: "dashboard" },
      },
      {
        id: "offers",
        title: "Offer a mod to the host",
        summary: "Got a mod the host doesn't? Suggest it.",
        steps: [
          "Select the mod on the Content page and click **Offer to host**.",
          "The host sees the list on their Dashboard and picks what to take.",
          "Everyone else then gets it from the host as usual.",
        ],
        tip: "Nothing is copied until the host accepts, and it can never replace one of the host's files.",
        keywords: "suggest send upload offer",
        go: { label: "Open Content", page: "content" },
      },
      {
        id: "chat",
        title: "Session chat",
        summary: "Talk without Discord open next to it.",
        steps: [
          "Every session has a chat on the Dashboard, on the LAN and over the internet.",
          "Write `@name` to get someone's attention. They get a notification if SyncCrate is in the background.",
        ],
        tip: "Messages only last for the session.",
        keywords: "message talk chat mention",
        go: { label: "Open the Dashboard", page: "dashboard" },
      },
    ],
  },
  {
    id: "mods",
    title: "Your mods",
    sections: [
      {
        id: "manage",
        title: "Manage mods",
        summary: "Browse, filter, switch off and tidy up.",
        steps: [
          "The Content page shows your mods by folder, as one list, or as a **Grid** of pictures, with real mod names and icons where mods include them.",
          "Filter by status, type or tag, and enable or disable one mod or a whole creator folder.",
          "Drag files onto the window to install them: each goes to the folder its type belongs in.",
          "Use **Find duplicates** to find identical copies, and **Check for updates** where the game supports it. For Sims 4, Minecraft and WoW (Retail, Classic, Classic Era, Forever) it also finds names, pictures and newer versions on CurseForge, sending only file fingerprints (not names or files) through synccrate.app.",
          "Creator doesn't allow re-uploads? Open the mod, paste their page under **Share as a link** and click **Save**. Friends get the link instead of a copy.",
        ],
        tip: "Press `/` or `Ctrl+F` to search.",
        keywords: "content disable enable tag duplicate update install drag drop grid pictures thumbnails link creator reupload patreon early access curseforge",
        go: { label: "Open Content", page: "content" },
      },
      {
        id: "fifty-fifty",
        title: "Find a broken mod",
        summary: "The 50/50 method, without moving folders by hand.",
        steps: [
          "On the Content page, click **Find a broken mod**, then **Start**. Half of your mods are turned off.",
          "Start the game, check whether the problem is still there, close the game, and answer **Still broken** or **It's fixed now**.",
          "SyncCrate halves again until one mod (or creator folder) is left. Even thousands of mods take about a dozen rounds.",
          "Keep the broken one off, or turn everything back on. Only mods the search turned off are turned back on.",
        ],
        tip: "Your progress is saved, so you can close SyncCrate while you play.",
        keywords: "50/50 fifty broken crash bug culprit bisect troubleshoot",
        go: { label: "Open Content", page: "content" },
      },
      {
        id: "workshop",
        title: "Steam Workshop mods",
        summary: "They can't sync, but you can match the host's in a few clicks.",
        steps: [
          "Steam keeps Workshop mods in its own folder, and only Steam can install them, so they never sync.",
          "Join the host as usual. Your **Content** page lists the host's Workshop mods you aren't subscribed to.",
          "Click **Open in Steam** next to each one, then **Subscribe** in Steam.",
          "When Steam has downloaded them, click **Check again**. Once you have them all, the list turns into a green note.",
        ],
        tip: "Hosting? **Who's connected** on your Dashboard shows how many of your Workshop mods each friend is missing.",
        keywords: "steam workshop subscribe rimworld zomboid cities skylines paradox stellaris tmodloader terraria arma gmod mods missing",
        go: { label: "Open Content", page: "content" },
      },
      {
        id: "sims4",
        title: "The Sims 4 tips",
        summary: "What SyncCrate does differently for Sims 4.",
        steps: [
          "CC shows the thumbnail and name stored inside each `.package`, and the creator from the `[Creator]` tag in its file name. Switch the Content page to **Grid** to browse it by picture; merged packages show how many items they hold.",
          "Disabled mods are renamed to `.disabled`, because the game also loads subfolders. Old `_Disabled` folders are fixed in one click.",
          "The health check on the Content page catches what stops CC from loading: mods switched off in the game's options, script mods more than one folder deep, packages deeper than `Resource.cfg` allows, a missing `Resource.cfg`, two copies of one script mod, and unextracted `.zip` files.",
          "It also finds Tray items saved into Mods and CC saved into Tray (neither works there), and script mods the game's own error report (`lastException`) names. Most have a one-click fix; close the game first.",
          "Outdated script mods are flagged after a game patch, and the thumbnail cache is cleared when new mods arrive.",
          "**Check for updates** finds names, pictures and newer versions on CurseForge for CC that doesn't carry its own, with a **What's new** link to the new file's page.",
          "Patreon early access or a \"no reupload\" creator? Open the item and use **Share as a link**: friends get the creator's page instead of a copy.",
          "The **Tray** page (under The Sims 4 in the sidebar) shows your saved households, lots and rooms and the CC each one uses. Joined to a host, it finds the CC they have that an item is missing, and **Get missing files** downloads only that.",
          "Saves are personal: a crew set leaves them out unless you tick them.",
          "To share ReShade or GShade presets, add **The Sims 4 (ReShade)** or **(GShade)** as a game.",
        ],
        keywords: "sims sims4 cc custom content script reshade gshade tray gallery household lot room missing cc health resource.cfg lastexception duplicate curseforge patreon link",
        go: { label: "Open Content", page: "content" },
        games: ["sims4", "sims4-reshade", "sims4-gshade"],
      },
      {
        id: "minecraft",
        title: "Minecraft tips",
        summary: "Modpack folders, updates and warnings for your mods.",
        steps: [
          "Modpack folders sync with the mods: **Mod Configs**, **Default Configs**, **Global Data Packs**, **KubeJS Scripts** and **CraftTweaker Scripts**, plus resource and shader packs as `.zip` files or folders. Each player's own settings stay on their PC: `options.txt`, video and shader choices, voice chat devices and logins.",
          "A modpack from the CurseForge app, Prism or the Modrinth app lives in its own instance folder, not `.minecraft`. In **Settings**, click **Browse** next to Minecraft Java and choose the folder that holds `mods`: the instance folder itself for CurseForge and Modrinth, the `minecraft` (or `.minecraft`) folder inside it for Prism and MultiMC.",
          "Jars show their real name, version and icon from the Fabric, Quilt or Forge info inside them.",
          "**Check for updates** asks Modrinth and CurseForge, and only suggests files for the same loader and Minecraft version. **What's new** opens the new file's changelog page.",
          "After a check, a mod whose required library isn't in your mods folder says **Needs mod** (for example \"Needs Fabric API\"), with a link to it on CurseForge.",
          "With three or more mods found on CurseForge, a jar made for another Minecraft version or loader than most of your mods says **Mismatch**, such as \"A Forge mod; most of your mods are Fabric\".",
        ],
        keywords: "minecraft fabric forge neoforge quilt jar modrinth curseforge dependency library version loader modpack config kubejs crafttweaker datapack resource pack shader prism instance",
        go: { label: "Open Content", page: "content" },
        games: ["minecraft_java"],
      },
      {
        id: "wow",
        title: "World of Warcraft tips",
        summary: "Addons, their settings and updates.",
        steps: [
          "Each addon shows its name from its `.toc` file. Addons and their settings (`WTF`, without your `Config.wtf`) sync as separate folders.",
          "For Retail, Classic, Classic Era and WoW Forever, **Check for updates** finds each addon on CurseForge by its folder and only suggests updates built for your client.",
          "WoW Forever is supported. Its install folder is confirmed at launch; if SyncCrate doesn't find it, choose the folder (the one with `Interface`) yourself.",
        ],
        keywords: "wow world of warcraft addon addons toc wtf curseforge forever classic retail",
        go: { label: "Open Content", page: "content" },
        games: ["wow_retail", "wow_classic", "wow_classic_era", "wow_forever", "wow_wotlk", "wow_tbc", "wow_vanilla", "wow_custom"],
      },
      {
        id: "bethesda",
        title: "Skyrim, Fallout and Oblivion tips",
        summary: "Same plugins, same load order, for everyone.",
        steps: [
          "Mods in `Data` sync, but never the base game, its DLC or paid Creation Club files.",
          "The load order syncs too: `Plugins.txt` (which plugins are on, in what order) and `loadorder.txt`, nothing else from that folder. A different load order shows up as a conflict: click **Use theirs** to match the host.",
          "Oblivion, Fallout 3 and New Vegas order plugins by file date; synced files keep the host's dates, so the order matches there too.",
          "Saves in `Documents/My Games` sync with the mods (not Starfield's yet).",
        ],
        tip: "Mod Organizer 2 keeps its own load order in each profile, which SyncCrate doesn't change. Vortex and playing without a mod manager use the synced one.",
        keywords: "skyrim fallout oblivion starfield new vegas bethesda plugins.txt loadorder load order esp esm esl vortex mo2 mod organizer",
        go: { label: "Open Content", page: "content" },
        games: ["skyrim_se", "skyrim_le", "fallout4", "fallout_new_vegas", "fallout_3", "oblivion", "starfield"],
      },
    ],
  },
  {
    id: "help",
    title: "Troubleshooting",
    sections: [
      {
        id: "connect",
        title: "Friends can't connect",
        summary: "It's almost always the firewall.",
        steps: [
          "On the **host** PC, click **Fix Windows Firewall** (in the Network Check on the Dashboard).",
          "Use **Test** with the host's IP to see whether it's reachable.",
          "Make sure everyone runs the same SyncCrate version.",
          "Guest Wi-Fi and some mesh routers keep devices apart: use the main network or the join code.",
        ],
        tip: "SyncCrate uses TCP port 9847 for sessions and UDP port 47625 for discovery.",
        keywords: "firewall port network connection failed cant connect",
        go: { label: "Open the Dashboard", page: "dashboard" },
      },
      {
        id: "report",
        title: "Report a problem",
        summary: "Copy diagnostics for a bug report.",
        steps: [
          "Click **Copy diagnostics** (in the Network Check on the Dashboard, or Settings → Application).",
          "Open a GitHub issue and paste it. It has your app version, system, connection status and recent errors.",
          "It never includes files, join codes, PINs, IP addresses or friends' names, and nothing is sent anywhere.",
        ],
        keywords: "bug report issue diagnostics github help error log",
        go: { label: "Open Settings", page: "settings" },
      },
      {
        id: "shortcuts",
        title: "Keyboard shortcuts",
        summary: "Get around faster.",
        steps: ["`Ctrl+Shift+S` opens Settings.", "`/` or `Ctrl+F` searches.", "`Esc` closes a dialog or clears the search."],
        keywords: "keyboard keys hotkeys",
      },
    ],
  },
];

/** Sections matching every word of `query` (title, summary, steps, tip, keywords). */
export function searchGuide(query: string): GuideGroup[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return GUIDE;
  const text = (s: GuideSection) => [s.title, s.summary, s.tip ?? "", s.keywords ?? "", ...s.steps].join(" ").toLowerCase();
  return GUIDE.map((g) => ({ ...g, sections: g.sections.filter((s) => words.every((w) => text(s).includes(w))) })).filter((g) => g.sections.length > 0);
}
