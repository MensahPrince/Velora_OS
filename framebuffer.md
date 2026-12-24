# A screen made of pixels

Velora's screen was VGA's text mode: 80 columns, 25 rows, 16 colours and 256 characters, all fixed by the hardware. Now Velora draws the characters itself. This is branch `feat/framebuffer`. Starting from UEFI needs it too, as there's no text mode there.

## What works now

- **1024x768 pixels:** 128 columns and 48 rows.
- **Any colour.** `COLORTERM=truecolor` tells Neovim, tmux and others so.
- **1018 characters,** among them Greek, Cyrillic, line drawing, Braille and the symbols status lines use. One the font doesn't have is drawn as ■. The font is Spleen 2.3.0 (`font/`, BSD licence).
- **Underlining.**
- **Scrolling back** with Shift+PageUp, as before.
- **QEMU and VirtualBox,** with either of VirtualBox's two graphics cards tried (VBoxVGA and VMSVGA). With any other display Velora stays in text mode.

## How it works

- `src/framebuffer.rs` switches the display to pixels, through two I/O ports (the "Bochs" interface), and draws one character cell at a time.
- `src/vga_buffer.rs` keeps what's on the screen in memory, and draws only the cells that changed. Scrolling moves cells in memory, never pixels.
- It draws about 60 times a second at most. What comes faster is caught up with by a thread, `screen`, so a program that prints a lot isn't held up.
- The display's memory is never read, and is mapped "write-combining", so the processor sends many pixels at once.

The ideas come from Linux's framebuffer console and its `bochs` driver, read as reference only.

## How fast

`cat` of a file of 70-character lines to the screen:

| | Before (text mode) | Now |
|---|---|---|
| QEMU with KVM | 2,000 lines: not done in 50 s | 100,000 lines: 0.28 s |
| QEMU without KVM | 2,000 lines: 6.6 s | 20,000 lines: 1.6 s |

An idle Velora uses as much of the processor as it did.

## Bugs found on the way

- **A panic while drawing was invisible:** showing it waited for the screen, which the code that panicked still held. It goes to the serial port first now, and then takes the screen.
- **The shell sometimes had no job control** ("can't access tty"), once in eight starts here: it could run before it was given the terminal. It gets the terminal first now, and 24 starts in a row were right. The old kernel had the same gap, though it never showed in eight starts.

## Tests

- **All 31 test programs** pass on the new screen, and `e2fsck` found the disks sound. `cargo test` passes, with new tests for drawing, the font, and drawing only what changed.
- **Looked at in screenshots:** colours and characters, Neovim, tmux, `vi`, 40,000 lines of output, scrolling back, and a panic made on purpose while the screen was in use.
- **1920x1080** with the larger font, in a kernel built for it.
- **Text mode,** on a display it doesn't know (QEMU's `-vga cirrus`).
- **VirtualBox 7.2,** both graphics cards.
- **Restarting** with `reboot`.

**Not tried:** VMware, which should stay in text mode, and any real display.

## Where it falls short

- **The size is fixed** at 1024x768 (`MODE` in `src/framebuffer.rs`), or with UEFI at what the firmware chose (`uefi.md`).
- **Wide characters** (Chinese, Japanese, emoji) aren't in the font, and accents sent as separate characters aren't combined.
- **No italics, blinking or separate bold letters:** bold is only brighter, as before.
- **No mouse** in the text console. Programs can have it: see `velocity.md`.
