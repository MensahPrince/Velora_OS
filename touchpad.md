# Touchpads on the board

In most laptops since about 2015 the touchpad isn't on the old keyboard controller any more, but on an I2C bus: two wires on the board, for slow chips. Touch screens and some keyboards are there too. The HP's touchpad most likely is. Linux was read to learn how it's done (`i2c-hid`, `i2c-designware`, `intel-lpss`); no code is from there.

**Tried so far only in QEMU,** with a pretend controller and touchpad.

## How it works

1. **Finding it.** An I2C bus can't be asked what's on it. The firmware's ACPI tables say, and they're programs: which touchpad is in this very laptop, and at which address, is often worked out from what the firmware found at power-on. So `src/aml.rs` runs them.
2. **The bus's controller** (`src/i2c/bus.rs`): Synopsys's "DesignWare", in Intel's and AMD's laptops alike. It's switched on, and given the timing that the firmware asks for.
3. **The touchpad** (`src/i2c/mod.rs`): it's woken and reset, and describes its reports as a USB mouse does (`src/hid.rs`). From there on it's a mouse, in `/dev/input/event1`.
4. **When there's news,** the touchpad pulls a pin down. Velora has no interrupts from such pins yet, so it looks at the pin every 4 ms, or every 12 ms when nothing has moved for 2 seconds (`src/i2c/pins.rs`). Only the pins of Intel's 11th to 13th generation laptops are known. On others, or if a pin turns out to be the wrong one, the touchpad itself is asked every 8 or 24 ms.

All of it happens in threads of its own, so starting up doesn't wait for it.

## The interpreter

It knows the usual instructions of ACPI 6.5, and runs only what's asked for: whether the touchpad is there, starting it and the devices it's in, what it uses, and where its description is. It doesn't set up the rest of the PC.

- **It can't hang or harm the kernel:** a program that goes on for too long, nests too deeply or makes no sense ends with an error in the log.
- **But it does what the firmware says** to registers and memory, as every system does.
- **It says it's Windows,** as Linux does, since that's what firmware is tested with.
- **Missing:** the embedded controller (the chip that has the battery and the lid), which some programs ask. They end with an error. Battery and lid are possible next steps with this interpreter.

## If it doesn't work

`dmesg | grep -e touch -e mouse` says what was found, and where it ended:

- `nothing on the board's I2C buses`: the firmware describes none, so the touchpad is on PS/2 (see the `[mouse]` line) or somewhere else.
- `a mouse` or similar: it answers, and should move the arrow in `pointer`.
- Anything else names the step that failed.

A file `/etc/no-touchpad` has them left alone.

## Tests

- **Against Intel's own interpreter** (`acpiexec`), on the ThinkPad's nine tables: 551 of 552 answers for its 208 devices are the same. The other one waits for the firmware, which isn't there in such a test. Then 66 small programs for the instructions: 65 are the same, and the last differs only in how it's printed.
- **`cargo test --test aml`:** methods, fields, names, what a touchpad uses, and tables that make no sense.
- **In QEMU,** with a pretend Intel controller and a table that describes a touchpad as laptops do: every movement and click arrives, once, in order. Also: without a pin, with a pin that never or always calls, reports longer than the controller's queue, a touchpad that needs waking, that never says it's reset, that isn't there, never answers, stops answering, describes itself wrongly, or keeps the bus busy.

## Missing

- **Gestures:** two fingers to scroll, tapping, and so on. The touchpad is used as the plain mouse it also is. For more, it has to be asked for all its fingers, and Velora has to make sense of them.
- **AMD's laptops:** the controller is the same and is looked for, but it's untried, and their pins aren't known.
- **Touchpads that aren't HID over I2C,** such as older ones by Elan and Synaptics.
