# How Velora looks

The rules for everything Velocity and its programs draw. A program doesn't pick its own colours or sizes: it takes them from here. If a rule turns out wrong, change it here and in the code together.

`design/islands.html` is a drawing of the desktop to click through in a browser. `design/look.html` is an older one, from before the circles, the islands and the dock. It shows more than what's built: see the end.

## What it should feel like

- **Every program belongs here.** Linux, Windows or our own: the same frame, menu, keys and settings.
- **Calm.** One accent colour, for what's chosen or in front. Space instead of lines.
- **Honest.** Only controls that work. No sound slider before there's sound.
- **Quick.** A press shows at once. Nothing makes anyone wait for an animation.
- **Its own.** We learn from other desktops and don't copy their looks: the title is on a slanted tab, and the top is two islands, not a bar. Taken over because the user wants them are the dock, and the three circles at the left of a window: red closes it, yellow puts it away, green fills the screen.
  Their colours stay the same in light and dark and with every accent. Behind other windows they're grey, and under the pointer they show their signs.

## Colours

By what they're for, in light and dark:

| Name | Light | Dark | For |
|---|---|---|---|
| ground | `F4F5F8` | `212329` | Windows, panels |
| raised | `FFFFFF` | `2C2F37` | Cards on a panel |
| sunk | `E6E8EE` | `17191E` | Text fields, side lists, title bars |
| words | `1B1D23` | `ECEDF1` | Text |
| faint | `5A5F6B` | `A3A8B4` | Less important text |
| line | `1B1D23`, 14% | `FFFFFF`, 12% | Edges |
| accent | `0E7489` | `4FC3D9` | What's chosen or in front |
| on accent | `FFFFFF` | `0C2026` | Text on the accent |
| soft | `D3E3E8` | `2B454E` | The chosen row in a list |
| danger | `B3372F` | `FF8A80` | What can't be undone |

- The accent can be changed in the settings. Each choice has a shade for light and one for dark, and its own `soft`.
- Text has a contrast of at least 4.5 to 1 with what's under it. A test checks that for every accent, light and dark.
- Colour is never the only sign: what's chosen also has a mark, a line or bolder text.
- The terminal stays dark in both.

## Sizes, in pixels

- **Space:** 4, 8, 12, 16 or 24. Nothing in between.
- **Corners:** 6 for small things, 8 for buttons and fields, 12 for windows, 14 for panels.
- **Heights:** the islands 40, the dock 60 (small 52, large 68), a title bar 34, a row 32, a button at least 26.
- **Text:** 12 for notes, 14 for nearly everything, 20 for a heading. Regular, and semibold for titles.
- **Fonts:** Adwaita Sans for the desktop, and Adwaita Mono, with equal widths, for the terminal and code. Both are free (`font/LICENSE-sans`, `font/LICENSE-mono`), and `scripts/make-desktop-fonts.py` makes our files from them.

## Depth

A child of a window, such as a menu or a question, takes the window's colours: `raised` with a little of the accent in it. The window shines through, blurred. How much shows how high it floats:

| | Its own colour | Shadow | For |
|---|---|---|---|
| the window | 100% | large | What one reads and works in |
| near | 87%, in the dark 94% | light | Menus, the bar below the things that are chosen, notes |
| far | 97% | darker | Questions that have to be answered first. The window behind is darker too |

- What shines through is always blurred, so letters are never behind letters. The test for contrast covers it.
- `parts::float` draws it. Nothing else makes something see-through.
- **The desktop's own panels,** which are the islands, the dock, the menu and the panel for turning off, are as solid as the user chooses, from 70% to 100%. 90% to begin with. With less than 70%, words on them couldn't be read over a white window. Where much shows through, the words are all white or all dark, and none are `faint`.
- The desktop draws only what has changed. A blur can't be drawn in part, so a change behind a panel draws all of that panel again.

## Shared parts

Button, switch, choice of a few, text field, list row, slider, scrollbar, card, panel, question ("Turn off?") and menu. Each is drawn in one place, and knows how it looks plain, under the pointer, pressed, chosen, reached by the keyboard, and switched off.

## Icons

One family: lines 1.8 thick on a grid of 24, with round ends. A program's icon is white lines on a square with round corners.

## Motion

- 120 ms for small things, 180 ms for windows. Fast at first, then slowing down.
- Only to show where something came from or went. Never for typing or scrolling.
- Built so far: the dock's sliding. To come: a way to switch motion off.

## What it costs

The processor draws everything, so large areas are solid. Only what floats is blurred, once each time it's drawn, and it's small.

## Where it is in the code

All in `disk/velocity/src`:

- `style.rs`: the colours and corners. Nothing else picks a colour of its own.
- `font.rs`: draws the letters. `icon.rs`: the icons, by the names that a `.desktop` file can give with `Icon=`.
- `parts.rs`: the shared parts. So far the button, the ring around what's chosen, the entry of a menu, the button that's only an icon, the scrollbar, the slider, and what menus, questions and the desktop's panels are on. `field.rs`: the text field. `text/page.rs`: a text of many lines. `chooser.rs`: the window for opening and saving.
- `server/look.rs`: the frame and the backgrounds. `server/panels.rs`: what floats over the windows, from `islands.rs`, `dock.rs` and `menu.rs`.

## Still to come

- The other shared parts, each with the first program that needs it.
- Workspaces and the panel on the right, as in the drawing.
- More motion: windows and menus.
- Kerning: moving pairs of letters such as "Te" closer.
- A program that's open when the look is changed keeps its old colours inside, except `settings`, Equinox and Meridian.
- Pictures as backgrounds. The six drawn ones until then.
