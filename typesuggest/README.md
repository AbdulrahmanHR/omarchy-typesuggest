# TypeSuggest

A blazing fast, native **Windows-style hardware keyboard text suggestion tool** for Linux on Wayland (Hyprland / wlroots), written in **Rust**.

---

## ✨ Features

- **Exact Windows Text Suggestions UX:**
  - Floats a compact 3-pill suggestion bar just below the text caret (above it near the bottom of the screen), starting from the very 1st letter typed.
  - Shows up only while you type or edit. Focusing a field, clicking, moving the caret, shortcuts and scrolling never bring it up; clicking elsewhere in the text closes it, and so does scrolling the caret off the top of the screen while the bar sits above it.
  - **Press `Up`** (or `Down`, with `select_key = "down"`): Enters suggestion navigation mode without moving the document caret.
  - **Press `Left` / `Right`**: Cycles between the suggestion pills.
  - **Press `Down` or `Escape`** (`Up` or `Escape`, with `select_key = "down"`): Cancels suggestion navigation and returns focus directly to the document caret (swallowing the key). Pressing the key that entered navigation again keeps you in the bar.
  - **Press `Enter`, `Space`, or `Tab`**: Commits the chosen candidate + trailing space and **swallows the keystroke** (preventing accidental message sending in chat apps like Discord, Slack, WhatsApp, Notion, etc.). Which keys commit and whether a space follows are configurable.
  - **Click a suggestion** (left mouse button): Commits that word the same way, without highlighting it first. The pointer turns into a hand over a suggestion, which is highlighted like a keyboard selection (`hover_highlight`).
- **Unrestricted Normal Typing & Caret Freedom:**
  - Words commit directly to the application; typing is never trapped in a locked pre-edit state.
  - Arrow keys and document navigation stay free; only the select key (`Up` by default) is taken while suggestions are showing, so in a terminal it moves into the bar instead of recalling shell history.
- **Contextual Trigram Language Model & Dynamic Phrase Learning:**
  - Embedded 320,000 contextual word pairs (`bigrams.tsv`) and 319,000 word triples (`trigrams.tsv`) to intelligently bias predictions based on sentence context (e.g. typing "m" after "good" suggests "morning" rather than "much", and after "as soon" it gets closer still).
  - Suggestions are scored by interpolating the three orders of word evidence — the word's own frequency, what follows the previous word, and what follows the previous two words — so a phrase can override a word that is simply more common elsewhere.
  - Learns which word you pick after which, saved to `~/.config/typesuggest/user_bigrams.tsv` (only pairs of words from the 50,000-word list, so codes, passphrases and names only the name list knows are never stored).
  - Can be toggled on/off on the fly via `--learn`/`--no-learn` or in configuration.
- **Microsecond Prefix Matching:**
  - High-performance in-memory Trie with top 50,000 common English words ranked by frequency.
  - Typical lookup latency, context scoring included: **~0.02 ms** (about 20 microseconds).
  - Preserves user capitalization (e.g. `prog` -> `program`, `Prog` -> `Program`, `PROG` -> `PROGRAM`).
  - Knows about 15,000 names, places, languages and acronyms and writes them properly however you type them (`lon` -> `London`, `eng` -> `English`, `fb` -> `FBI`, `iph` -> `iPhone`); a name typed in full in lowercase (`london`) is offered capitalized.
- **Identifier-Aware Completion:**
  - Completes only the segment you are typing inside `snake_case`, `kebab-case`, and `camelCase` names, leaving the rest of the identifier untouched (`myProg` -> `myProgram`, `get_prog` -> `get_program`, `HTTPServ` -> `HTTPService`).
- **Bidirectional Retro-Editing & Cross-Word Navigation:**
  - Editing an existing word (after clicking or moving the caret into it) offers completions of the word at the caret, read from the app's own text where it reports it.
  - Committing cleanly replaces both the prefix before the cursor and the suffix after the cursor.
  - Full support for terminal shortcuts (`Ctrl+W`, `Ctrl+U`, `Ctrl+K`, `Ctrl+A`, `Ctrl+E`).
- **Follows Your Omarchy Theme & HiDPI Crispness:**
  - Minimalist 3-pill bar that takes its colors from the current Omarchy theme and follows theme switches automatically. Without Omarchy it uses a dark teal palette (`#060f12` background, `#7fc9c4` cyan accent).
  - Rendered at 2x for crisp text on scaled displays, using Liberation Sans or DejaVu Sans (or Segoe UI if installed under `~/.local/share/fonts/windows`), or any font you configure.
- **Lightweight:**
  - Event-driven: 0% CPU while idle.
  - ~200 MB RAM (the 50,000-word dictionary and the 320,000-pair and 319,000-triple language model are kept in memory).
  - Single ~13 MB binary with the dictionary and language model embedded.

---

## ✅ Requirements

- A Wayland compositor with `zwp_input_method_v2` and `zwp_virtual_keyboard_v1` (Hyprland, Sway and other wlroots compositors).
- **Only one input method can run at a time.** Omarchy starts Fcitx5 by default; disable it first, otherwise TypeSuggest exits with *"Input method unavailable"* (and the service is not restarted):
  ```bash
  systemctl --user disable --now omarchy-fcitx5.service
  ```
- Rust toolchain (`cargo`), only to build from source.

## 🧩 App Compatibility

Suggestions appear in apps that support the Wayland `text-input-v3` protocol. In every other app (XWayland programs, games, apps without IME support) TypeSuggest stays out of the way and passes keys through untouched.

An input method only hears about the mouse over its own bar, and terminals never report that a click moved their caret. So that a click anywhere closes the bar, TypeSuggest adds three mouse binds to Hyprland while it runs (`mouse:272`, `mouse:273` and `mouse:274` without modifiers, Hyprland 0.56 or later). They are non-consuming, so every click still reaches the app under the pointer, and they only post a `custom>>typesuggest-click` event on Hyprland's event socket. Nothing is written to your config, and binds of your own on the same buttons are left alone. TypeSuggest checks that Hyprland lists them as non-consuming, switching them off otherwise, adds them again after a config reload, and switches them off when it stops. While `hyprctl configerrors` has something to report, it waits for the next clean reload instead, because talking to Hyprland's Lua would clear that list.

| App type | Status | Notes |
|---|---|---|
| Terminals (foot, Ghostty and others with Wayland IME support) | ✅ | |
| GTK 3 / GTK 4 apps | ✅ | |
| Qt 6 apps | ✅ | Needs `QT_IM_MODULE=wayland` or unset (Omarchy sets it to `fcitx`); see below |
| Chromium, Brave, Chrome | ✅ | Needs `--enable-wayland-ime`; see below |
| Electron apps (Notion, Obsidian, VS Code, ...) | ✅ | Needs `--enable-wayland-ime`; see below |
| XWayland apps | ➖ | No suggestions; typing is unaffected |

To turn TypeSuggest off in particular apps, list their window classes in `disabled_apps` (see Configuration below).

On Omarchy, the plugin's *Install TypeSuggest* button offers to make the Chromium, Electron and Qt changes below for you (and its uninstall script undoes them).

**Chromium and Electron apps:** add these lines to the app's flags file (e.g. `~/.config/brave-flags.conf`, `~/.config/chromium-flags.conf`, `~/.config/electron-flags.conf`), then fully restart the app:
```text
--ozone-platform=wayland
--enable-wayland-ime
--force-device-scale-factor=1
```
`--force-device-scale-factor=1` is only needed when the desktop text size is not the default (e.g. Omarchy's *Text size* setting, GNOME's text scaling factor). Chromium applies that factor internally but does not account for it in the caret position it reports, so without the flag the bar drifts right and below the caret. The flag keeps your display scaling; these apps then ignore the custom text size.

**Qt apps on Omarchy:** Omarchy points Qt at Fcitx5 (`QT_IM_MODULE=fcitx` in `/usr/lib/environment.d/10-omarchy-fcitx.conf`). Override it with a file of your own, then log out and back in:
```bash
mkdir -p ~/.config/environment.d
echo 'QT_IM_MODULE=wayland' > ~/.config/environment.d/90-typesuggest.conf
```

---

## 🚀 Installation & Usage

### 1. Install

**Omarchy:** add the [TypeSuggest Omarchy plugin](https://github.com/AbdulrahmanHR/omarchy-typesuggest) for a bar icon with on/off and quick settings; its *Install TypeSuggest* button does everything below for you.

**Prebuilt binary** (x86_64), from the [latest release](https://github.com/AbdulrahmanHR/omarchy-typesuggest/releases/latest):
```bash
curl -fLO https://github.com/AbdulrahmanHR/omarchy-typesuggest/releases/latest/download/typesuggest-x86_64
curl -fLO https://github.com/AbdulrahmanHR/omarchy-typesuggest/releases/latest/download/typesuggest-x86_64.sha256
sha256sum -c typesuggest-x86_64.sha256 && install -Dm755 typesuggest-x86_64 ~/.local/bin/typesuggest
typesuggest --enable-autostart
systemctl --user start typesuggest
```

**From source** (needs Rust):
```bash
cargo build --release
mkdir -p ~/.local/bin
cp target/release/typesuggest ~/.local/bin/typesuggest
typesuggest --enable-autostart   # writes a user unit pointing at this binary
```

### 2. Run Manually
```bash
typesuggest
```

### Uninstall
If you installed it by hand as above, remove it by hand. The Omarchy plugin's
`uninstall-typesuggest.sh` deletes only a program and unit its own setup recorded,
so it keeps a copy you installed yourself (and a `typesuggest.service` you wrote,
together with the program that unit runs) and tells you what to remove.
```bash
typesuggest --disable-autostart
systemctl --user stop typesuggest
rm -f ~/.local/bin/typesuggest ~/.config/systemd/user/typesuggest.service
rm -rf ~/.config/typesuggest      # settings and learned phrases
systemctl --user enable --now omarchy-fcitx5.service   # Omarchy: bring Fcitx5 back if you disabled it
```

### 3. Autostart & Service Management
TypeSuggest provides built-in commands to easily manage background execution and autostart on login:

```bash
# Enable autostart on login (creates user unit and enables it)
typesuggest --enable-autostart

# Check autostart and active running status
typesuggest --status

# Toggle service on or off at runtime
typesuggest --toggle

# Disable autostart on login
typesuggest --disable-autostart
```

You can also control the systemd user service directly:
```bash
systemctl --user status typesuggest.service
systemctl --user start typesuggest.service
systemctl --user stop typesuggest.service
systemctl --user restart typesuggest.service
```

> **Tip:** You can bind `--toggle` to a keyboard shortcut. On Omarchy, add this to `~/.config/hypr/bindings.lua`:
> ```lua
> o.bind("SUPER + CTRL + I", "Toggle TypeSuggest", "typesuggest --toggle")
> ```

---

## ⌨️ Controls & Keybindings

| Key | When Idle / Typing | When in Suggestions Navigation (after the select key) |
|---|---|---|
| **Letters / Numbers** | Types normally into application | Leaves navigation and types normally |
| **`Up`** | **Enters suggestions navigation** (highlights pill 1); with `select_key = "down"` it moves the caret up instead | Stays in navigation (swallowed); with `select_key = "down"` it **cancels navigation** instead |
| **`Right`** | Moves caret right in document | Cycles to next suggestion pill |
| **`Left`** | Moves caret left in document | Cycles to previous suggestion pill |
| **`Down` / `Escape`** | Moves caret down / unfocuses; with `select_key = "down"`, `Down` **enters suggestions navigation** instead | **Cancels navigation** (returns to caret without moving, swallowed); with `select_key = "down"`, `Down` stays in navigation instead |
| **`Enter` / `Return`** | Inserts newline / submits in app | **Commits candidate + space** (swallowed, zero accidental chat sends) |
| **`Space`** | Inserts space in document | **Commits candidate + space** (swallowed) |
| **`Tab`** | Indents / tabs in app | **Commits candidate + space** (swallowed) |
| **Left click** on a suggestion | **Commits that suggestion + space** while the bar shows | **Commits that suggestion + space**, whichever pill is highlighted |

Hovering a suggestion highlights it. Before the select key (`Up` by default) the highlight only shows what a click would take, and keys type as usual; once you are in navigation, the selection follows the mouse, so an accept key takes the hovered word. With `hover_highlight = false` there is no highlight and the selection does not follow the mouse; the pointer still turns into a hand over a suggestion.

A click within a moment (0.3 s) of the bar appearing or changing its words is ignored, so the second click of a double click, or a click aimed at the text as the bar pops up, never takes a word. If the bar appears under a mouse that has not moved, move it slightly before clicking: Hyprland does not tell TypeSuggest where a still pointer is, so such a click takes no word (with the bar above the caret it hides the bar instead).

The key that enters navigation (`select_key`, `Up` or `Down`), the keys that commit (`accept_keys`) and the space after the word (`trailing_space`) can be changed in the configuration. A key left out of `accept_keys` ends navigation and reaches the app as usual, so with `accept_keys = space, tab` Enter always sends your message. With `tab_accepts_first = true`, Tab takes the first suggestion straight away, no select key needed. With `number_select = "alt"` (or `"ctrl"`), each suggestion shows a small number, and holding that modifier while pressing the number takes it; with `"plain"` the number key alone does.

With `predict_next_word = true`, the bar also shows right after a space, before any letter of the next word, with the words that usually follow the one you just wrote ("how are " offers "you"), and again after you take a suggestion. Take one with the select key and an accept key, a click, or a modifier with its number. Tab and a number key alone never take a prediction, so shell completion and typing numbers work as usual. Nothing is predicted at the start of a field, after a full stop, or after a word the language model has no phrases for.

---

## ⚙️ Configuration

TypeSuggest automatically generates a configuration file at `~/.config/typesuggest/config.toml` on first run. Edits take effect the next time you focus a text field; there is no need to restart the service.

```toml
# ~/.config/typesuggest/config.toml

# Enable or disable dynamic learning of user bigrams/phrases
learn = true

# Minimum number of letters typed before suggestions popup appears (default: 1)
min_prefix_length = 1

# Maximum number of suggestion pills to display in popup bar (1 - 5, default: 3)
max_candidates = 3

# Size of the suggestion bar as a multiplier of the default size (0.5 - 3.0, default: 1.0)
bar_scale = 1.0

# Show the bar "below" (default) or "above" the text caret
bar_position = "below"

# Bar colors: "omarchy" follows the current Omarchy theme, "default" always uses the
# built-in dark teal palette (default: "omarchy")
theme = "omarchy"

# Optional color overrides that win over the theme, as "#rrggbb" or "#rrggbbaa" (default: unset)
color_background = ""
color_border = ""
color_pill = ""
color_pill_border = ""
color_text = ""
color_accent = ""
color_accent_text = ""

# Arrow key that moves into the suggestions while they show: "up" or "down" (default: "up")
select_key = "up"

# Keys that commit the highlighted suggestion after the select key (default: enter, space, tab)
accept_keys = enter, space, tab

# Tab takes the first suggestion without the select key (default: false)
tab_accepts_first = false

# Alt or Ctrl with 1 to 5 (or 1 to 5 alone, "plain") takes that suggestion; numbers show on
# the bar (default: "off")
number_select = "off"

# Insert a space after the committed word (default: true)
trailing_space = true

# Suggest the next word after a space, before you type any of it (default: false)
predict_next_word = false

# Capitalize suggestions at the start of a sentence (default: true)
capitalize_sentences = true

# Highlight the suggestion under the mouse (default: true)
hover_highlight = true

# With bar_position = "above": hide the bar when the mouse moves over the empty area above it
# (default: false, the bar hides only when that area is clicked)
mouse_hides_bar = false

# Hyprland window classes where TypeSuggest stays off (default: none)
disabled_apps =

# Suggest similar words for typos when nothing matches the typed prefix (default: true)
typo_correction = true
show_corrections = true

# Never suggest profanity, sexual slang or slurs (default: true)
filter_offensive = true

# Font for the suggestion bar: a family name or a .ttf/.otf path (default: "" = built-in choice)
font = ""
```

| Setting | Default | Description |
|---|---|---|
| `learn` | `true` | Learn your phrases and rank them higher in future suggestions. |
| `min_prefix_length` | `1` | Letters typed before suggestions appear (1 - 10). |
| `max_candidates` | `3` | Number of suggestion pills (1 - 5). |
| `bar_scale` | `1.0` | Bar size multiplier (0.5 - 3.0). |
| `bar_position` | `"below"` | `"below"` or `"above"` the caret. Near the bottom of the screen the bar always goes above. With `"above"`, Hyprland gives the empty area above the bar to the input method while the bar shows, so a click or scroll there only hides the bar: move the mouse a little, then click the text again. With `mouse_hides_bar = true` the bar hides as soon as the mouse moves over that area instead, so reach the bar from below or from the side. Moving the mouse onto the bar never hides it. |
| `theme` | `"omarchy"` | `"omarchy"` takes the bar colors from the current Omarchy theme (`$XDG_STATE_HOME/omarchy/current/theme/colors.toml`) and follows theme switches automatically, falling back to the built-in palette when no Omarchy theme is found. `"default"` always uses the built-in dark teal palette. |
| `color_background`, `color_border`, `color_pill`, `color_pill_border`, `color_text`, `color_accent`, `color_accent_text` | unset | Override single colors (bar background and border, unselected pill background, border and text, selected pill background and text) as `"#rrggbb"` or `"#rrggbbaa"`. Invalid values are ignored. |
| `select_key` | `"up"` | Arrow key that moves into the suggestions while they show: `"up"` or `"down"`. The other arrow then moves the caret as usual. In navigation, the other arrow or `Escape` goes back to the text, and pressing the select key a second time closes the bar and reaches the app (so Up Up recalls a terminal's history). |
| `accept_keys` | `enter, space, tab` | Keys that commit the highlighted suggestion. Any of `enter`, `space`, `tab`; also written as `["enter", "tab"]`. Other keys end navigation and reach the app. |
| `tab_accepts_first` | `false` | Tab commits the first suggestion while the bar shows, without pressing the select key first. Once you are in navigation, Tab takes the highlighted word as usual. Tab reaches the app when no suggestions show. |
| `number_select` | `"off"` | `"plain"`: press a suggestion's number to take it; while suggestions show, those digits no longer type (so "mp3" needs the bar dismissed first, e.g. with Escape). `"alt"` or `"ctrl"`: hold it and press a suggestion's number (digits row or keypad) to take that suggestion; each suggestion then shows its number. Only that modifier on its own counts, and only while the bar shows, so Ctrl+1 or Alt+1 reaches the app otherwise. With `"alt"`, an app that opens its menu on a lone Alt press (Firefox) may show its menu bar afterwards; `"ctrl"` avoids that. |
| `trailing_space` | `true` | Add a space after the committed word. The accept key itself is still swallowed. |
| `predict_next_word` | `false` | Right after a space (and after a taken suggestion), show the words that usually follow the word before, from the bigram and trigram tables and your learned phrases. Tab and a number key alone never take a prediction. |
| `capitalize_sentences` | `true` | At the start of a sentence (start of the text, or after `.`, `!`, `?` or a new line) suggestions start with a capital, so typing "hel" offers "Hello" and taking it replaces what you typed. Not after a comma, inside a URL or file name, or when the word before the caret is unknown. At a shell prompt the first word of a command stays lowercase. Words you typed with a capital are left as they are, and learning stores the lowercase form. |
| `hover_highlight` | `true` | Highlight the suggestion under the mouse the way the keyboard selection is shown. A click takes the word under the mouse either way. |
| `mouse_hides_bar` | `false` | Only with `bar_position = "above"`: hide the bar as soon as the mouse moves over the empty area above it, so a click there always reaches the text. Off, the bar stays until that area is clicked. |
| `disabled_apps` | none | Window classes where TypeSuggest does nothing at all, e.g. `code, org.wezfurlong.wezterm` or `["code", "steam*"]`. Matching is case-insensitive and a trailing `*` matches any suffix. Find a window's class with `hyprctl activewindow`. |
| `typo_correction` | `true` | Corrects misspellings: a clearly misspelled word is replaced by the likely one (`teh` -> `the`), and when nothing starts with the typed letters, similar words are suggested. Close slips (a neighbouring key, swapped or doubled letters) count as small mistakes. |
| `show_corrections` | `true` | With `typo_correction`, also show a likely correction after the first suggestion even when other words match (`wich` -> `Wichita`, `with`). Turn it off to see corrections only when they clearly beat what you typed or nothing else matches. Also the "Show likely corrections" switch in the bar panel. |
| `filter_offensive` | `true` | Never suggest the profanity, sexual slang and slurs in [`data/blocked_words.txt`](data/blocked_words.txt) (whole words and their possessives). A word you list in `words.txt` is suggested anyway. |
| `font` | `""` | Empty uses Segoe UI (if installed under `~/.local/share/fonts/windows`), then Liberation Sans, then DejaVu Sans. A family name (e.g. `"Inter"`, or a fontconfig pattern like `"Inter:bold"`) is looked up with `fc-match`; a value containing `/` is a font file path (`~/` allowed). Fonts that cannot be loaded fall back to the default with a warning in the log. |

Omarchy theme switches are picked up the same way, the next time a text field is focused. Command-line options (below) keep overriding the file after it is reloaded.

### CLI Commands & Overrides
Any setting or service operation can be controlled from the command line:
```bash
typesuggest --enable-autostart   # Enable automatic startup on login
typesuggest --disable-autostart  # Disable automatic startup
typesuggest --status             # Check autostart and service running state
typesuggest --toggle             # Quickly toggle suggestions on/off
typesuggest --no-learn           # Run in private / incognito mode without updating bigrams
typesuggest --show-learned       # Display all learned bigrams and usage counts
typesuggest --clear-learned      # Reset all dynamically learned phrases
typesuggest --min-prefix 2       # Only show suggestions after typing at least 2 letters
typesuggest --max-candidates 5   # Display up to 5 pills instead of 3
typesuggest --bar-scale 1.25     # Make the suggestion bar 25% larger
typesuggest --bar-position above # Show the suggestion bar above the caret
typesuggest --set bar_scale 1.25 # Change a setting in config.toml (validated)
typesuggest --config-json        # Print the settings in config.toml as JSON
typesuggest --no-typo-correction # Only suggest words that start with the typed letters
```

---

## 🔒 Privacy & Security

TypeSuggest is an input method, so **every key you press passes through it** before reaching the app. It is a local program: it opens no network connections (the systemd unit only allows local sockets), and it keeps the text of the line you are typing in memory only while that field is focused.

- **Stored on disk:** only learned word pairs, and only when both words are in the dictionary (or your `words.txt`), in `~/.config/typesuggest/user_bigrams.tsv` (mode 600). Turn it off with `learn = false`; view it with `typesuggest --show-learned`; erase it with `typesuggest --clear-learned`.
- **Passwords:** suggestions switch off and nothing is recorded when:
  - an app marks the field as a password, PIN or sensitive data (GTK, Qt, Chromium and Electron password fields);
  - a terminal is reading a password with echo turned off (sudo, ssh, passwd, `read -s`, git, mysql, …), including inside tmux, screen and zellij;
  - a known credential program runs in the focused terminal (sudo, su, doas, passwd, pkexec, ssh, pinentry, …), or an authentication dialog (polkit, pinentry) is focused.
- **Limits:** a password prompt that is neither started from the terminal nor reading in line mode is not recognised, e.g. GnuPG's curses pinentry (started by gpg-agent, drawing its own input). Add such apps to `disabled_apps` if you need certainty.
- No core dumps are written for the TypeSuggest process.

---

## 📖 Custom Vocabulary

Add your own custom words, names, or technical terms in `~/.config/typesuggest/words.txt` (one per line). They are automatically given top suggestion priority on startup. Write a word with its capitals (`Hyprland`, `GraphQL`) to have it suggested that way however you type it.

Example:
```text
# ~/.config/typesuggest/words.txt
Omarchy
Hyprland
kubernetes
Wayland
```

---

## 🧪 Testing

```bash
../scripts/test.sh               # everything a release is checked with
cargo test --test behaviour      # end-to-end behaviour with the built-in dictionary
cargo run --release --example bench   # load time and lookup latency
```

[`tests/behaviour.rs`](tests/behaviour.rs) drives the state machine the way the daemon does,
as a terminal (keys only) and as a GUI field (keys plus the app's text reports), so no Wayland
session is needed.

---

## 📄 License & Credits

The code is MIT licensed; see [LICENSE](LICENSE). The built-in data keeps its own licenses (details and changes in [`data/README.md`](data/README.md)):

- **Word list:** [FrequencyWords](https://github.com/hermitdave/FrequencyWords) by Hermit Dave, from OpenSubtitles 2018 — [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/)
- **Word pairs and triples:** built from [Tatoeba](https://tatoeba.org) English sentences — [CC BY 2.0 FR](https://creativecommons.org/licenses/by/2.0/fr/)

The Rust libraries compiled into the binary and their licenses are listed in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

