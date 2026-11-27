# Steam Game Picker

Too many games, no idea what to play? This desktop app picks one from your Steam library, shows it with its own Steam artwork, and starts it in Steam.

It reads Steam's local files, so it needs no login and no API key. Linux only for now.

## Run it

```sh
cargo run --release
```

To install it and add it to your application menu, with its icon:

```sh
cargo install --path .
cp assets/steam-game-picker.desktop ~/.local/share/applications/
mkdir -p ~/.local/share/icons
cp -r assets/icons/hicolor ~/.local/share/icons/
```

On Wayland the window takes its icon from this installed `.desktop` file, so without it the window shows a generic icon.

To start it from inside Steam, use **Games > Add a Non-Steam Game to My Library** and choose Steam Game Picker. Steam can't show it as a native part of its own interface.

If Steam is in an unusual place, start the app with `--steam-dir <path>`.

## Use it

The app opens on a pick. **Play** starts it, or **Install** opens Steam's install dialog if it isn't installed. **Reroll** spins for another game, and you can also click any game in the list. The shortcuts are `P` for Play or Install and `R` for Reroll.

The three buttons above the list set what you're in the mood for:

| Button | Picks |
| --- | --- |
| Current | Games you've put hours into and played lately |
| Forgotten | Games you loved but haven't touched in a long time |
| Backlog | Installed games you've barely started |

**Adjust ranking** has the same controls as sliders, and your settings are remembered:

- **Hours played** and **Last played** set how much each one counts. Left of centre prefers the opposite: fewer hours, or long untouched.
- **Skip games played in** leaves out games you played in the last few days (3 by default).
- **Minimum rating** leaves out games below that overall percentage of positive reviews (no minimum by default). Games with too few reviews for a score are left out too, but games whose rating couldn't be loaded stay in.
- **Supported OS** limits your picks to the ticked kinds of game. With nothing ticked, every game is on offer. Ticking anything Linux related also hides games Steam marks as unsupported on SteamOS, such as Battlefield 6 and Call of Duty with their anti-cheat, even if they list Linux. See the table below.
- **Pick from** sets how many of the top games are on offer (20 by default).

The **Supported OS** checkboxes use Steam's local data, so they need no connection or API key:

| Checkbox | Games |
| --- | --- |
| Linux | Steam lists Linux as a supported OS |
| Proton | Windows games Valve rates Playable or Verified on SteamOS |
| Unrated | Windows games Valve hasn't rated on SteamOS, which may not run |
| No OS listed | Steam lists no OS, which is common for older games |
| Windows | Steam lists Windows as a supported OS |
| macOS | Steam lists macOS as a supported OS |

**Windows** and **macOS** on their own keep games that are unsupported on Linux. Tick any of the others as well and those games are hidden again. This app only runs on Linux for now, so **Play** can't start a game that doesn't run there.

## Steam ratings

Each pick shows its **Overall** rating and its **Recent** rating, from the last 30 days, in the store's own wording, such as "Very Positive · 92% of 1,234". The list shows the overall percentage, and hovering over any other game in it shows both ratings. Ratings don't affect the ranking.

They're downloaded from Steam, sending only the game IDs: overall ratings for your whole library when it loads, and recent ones when a game appears on screen. A game with fewer than 10 reviews shows only the number of reviews, as in the store. If Steam can't be reached, the rating says **Unavailable** until you restart the app.

## Exclude games

**Exclude** keeps a game out of your picks for good, like a free game from a bundle you'll never play. It's saved right away, and **Undo** appears straight after in case of a misclick.

To change your mind, press **Excluded** above the list. The list and **Reroll** then cover only your excluded games, and **Include again** puts the one on screen back in your picks. **Back to all games** returns you to the normal picks.

## How games are ranked

Each game gets a score from 0 to 1, combining two values:

- **Playtime**, on a log scale so one 3000 hour game doesn't flatten the rest.
- **Recency**, which halves for every 90 days the game stays unplayed.

The pick is random among the top games, and higher scores are more likely. Your Hidden collection, tools and demos are left out.

## Artwork

Artwork comes from Steam's local cache in `appcache/librarycache`. Anything missing there is downloaded from Steam's public CDN, sending only the game's ID. A game with no artwork anywhere shows its name instead.

## Including never-played games

Steam only keeps local play data for games you have launched, so games you've never started don't show up by default. Games you no longer own can also still appear, because their play data stays behind.

To use your exact library, get a free [Steam Web API key](https://steamcommunity.com/dev/apikey) and paste it under **Adjust ranking**. It's saved in `~/.config/steam-game-picker/api_key`, readable only by you. The `STEAM_API_KEY` environment variable also works and takes priority.

If the API call fails, the app says so and uses local data.

## Development

```sh
cargo test
```

The earlier command line version is in `python/`.

Fira Sans is bundled in `assets/fonts` under the SIL Open Font License (`assets/fonts/OFL.txt`).

The icon's source is `assets/steam-game-picker-logo.psd`, made in PhotoCraft. `assets/steam-game-picker.png` and the sizes in `assets/icons/hicolor` are exported from it.
