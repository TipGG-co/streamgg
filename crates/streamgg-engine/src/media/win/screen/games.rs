//! Which windows are a game's: the rules, without the system calls, so that their tests run on
//! every system.
//!
//! They go by what the system tells anyone about a window and its program. Nothing is loaded into
//! a game, and neither its memory nor its modules are read, so there is nothing for anti-cheat
//! software to object to.

/// Folders the shops install games into, one folder below for each game.
const GAME_FOLDERS: [&str; 4] = [
    r"\steamapps\common\",
    r"\epic games\",
    r"\riot games\",
    r"\xboxgames\",
];

/// Programs that are not games though they fill a screen or are in a game folder.
const NOT_GAMES: [&str; 37] = [
    // The desktop, the frame of Store apps, and StreamGG.
    "explorer.exe",
    "applicationframehost.exe",
    "streamgg.exe",
    // The shops' own programs.
    "epicgameslauncher.exe",
    "riot client.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "steam.exe",
    "steamwebhelper.exe",
    // Browsers.
    "arc.exe",
    "brave.exe",
    "chrome.exe",
    "chromium.exe",
    "firefox.exe",
    "msedge.exe",
    "opera.exe",
    "vivaldi.exe",
    "zen.exe",
    // Players.
    "microsoft.media.player.exe",
    "mpc-be64.exe",
    "mpc-hc64.exe",
    "mpv.exe",
    "potplayermini64.exe",
    "spotify.exe",
    "vlc.exe",
    "wmplayer.exe",
    // Work, chat and streaming.
    "code.exe",
    "discord.exe",
    "ms-teams.exe",
    "obs64.exe",
    "powerpnt.exe",
    "slack.exe",
    "streamlabs obs.exe",
    "telegram.exe",
    "windowsterminal.exe",
    "zoom.exe",
    // Sold on Steam, always the size of the screen.
    "wallpaper64.exe",
];

/// The file name in the path of a program.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('\\').next().unwrap_or_default()
}

/// Whether the program at `path` is a game: `recorded` by Windows as one, in a shop's game
/// folder, or with a window that covers its screen. The last is asked only when needed.
pub(crate) fn is_game(
    path: &str,
    recorded: &[String],
    covers_screen: impl FnOnce() -> bool,
) -> bool {
    let path = path.to_lowercase();
    if NOT_GAMES.contains(&file_name(&path)) {
        return false;
    }
    recorded.iter().any(|game| game.to_lowercase() == path)
        || GAME_FOLDERS.iter().any(|folder| path.contains(folder))
        || covers_screen()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROBLOX: &str = r"C:\Users\me\AppData\Local\Roblox\Versions\1\RobloxPlayerBeta.exe";

    fn windowed(path: &str) -> bool {
        is_game(path, &[ROBLOX.to_uppercase()], || false)
    }

    #[test]
    fn a_game_is_known_by_its_folder_or_by_the_record_of_windows() {
        assert!(windowed(ROBLOX));
        assert!(windowed(
            r"D:\SteamLibrary\steamapps\common\Dota 2\dota2.exe"
        ));
        assert!(windowed(
            r"C:\Riot Games\VALORANT\live\VALORANT-Win64-Shipping.exe"
        ));
        assert!(!windowed(r"C:\Windows\System32\notepad.exe"));
        // The system did not say which program it is.
        assert!(!windowed(""));
    }

    #[test]
    fn a_window_that_covers_its_screen_is_a_game_unless_its_program_is_known_not_to_be() {
        let full = |path| is_game(path, &[], || true);
        assert!(full(r"D:\Portable\game.exe"));
        assert!(full(""));
        assert!(!full(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        assert!(!full(r"C:\Windows\explorer.exe"));
    }

    #[test]
    fn a_shops_own_program_is_not_a_game() {
        assert!(!windowed(
            r"C:\Program Files (x86)\Epic Games\Launcher\Portal\Binaries\Win64\EpicGamesLauncher.exe"
        ));
        assert!(!windowed(
            r"C:\Riot Games\Riot Client\RiotClientServices.exe"
        ));
    }
}
