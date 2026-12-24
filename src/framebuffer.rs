// ============================================================
// framebuffer.rs
// A screen made of pixels: memory with 32 bits for each, which the display
// shows as it is. Unlike VGA's text mode, nothing draws characters for us,
// so this does, from a font in the kernel (font/, made by
// scripts/make-font.py). src/vga_buffer.rs decides what's on the screen, and
// asks for one character cell at a time.
//
// The mode is set through the "Bochs VBE" interface: two I/O ports that the
// display cards of QEMU and VirtualBox have. Under UEFI the firmware has set
// one already, on any display, and the loader says where it is. Linux's
// drivers/gpu/drm/tiny/bochs.c and its framebuffer console were read as
// reference only.
//
// Writing to the display is much slower than to memory, and reading from it
// slower still. So it's never read, and it's mapped "write-combining", which
// lets the processor send pixels many at a time.
// ============================================================

use crate::handoff::Screen;
use crate::memory;
use crate::pci;
use crate::vga_buffer::{Cell, STYLE_CURSOR, STYLE_UNDERLINE};
use x86_64::instructions::port::Port;

/// The size asked for: it fits in a window on most screens.
const MODE: (usize, usize) = (1024, 768);

// The Bochs interface: a register's number goes to the first port, and its
// value to or from the second.
const INDEX_PORT: u16 = 0x1CE;
const DATA_PORT: u16 = 0x1CF;
const REG_ID: u16 = 0;
const REG_WIDTH: u16 = 1;
const REG_HEIGHT: u16 = 2;
const REG_DEPTH: u16 = 3;
const REG_ENABLE: u16 = 4;
const REG_LINE_WIDTH: u16 = 6;
const REG_X_OFFSET: u16 = 8;
const REG_Y_OFFSET: u16 = 9;
/// On, with all of its memory in one piece.
const ENABLE: u16 = 0x01 | 0x40;

/// A font, as scripts/make-font.py describes it.
pub struct Font {
    data: &'static [u8],
}

static SMALL: Font = Font { data: include_bytes!("../font/spleen-8x16.font") };
static LARGE: Font = Font { data: include_bytes!("../font/spleen-12x24.font") };

impl Font {
    fn number(&self, index: usize) -> u16 {
        u16::from_le_bytes([self.data[2 * index], self.data[2 * index + 1]])
    }
    fn width(&self) -> usize {
        self.number(0) as usize
    }
    fn height(&self) -> usize {
        self.number(1) as usize
    }
    fn count(&self) -> usize {
        self.number(2) as usize
    }

    fn find(&self, c: char) -> Option<usize> {
        let code = u16::try_from(c as u32).ok()?;
        if (0x20..0x7F).contains(&code) {
            return Some(code as usize - 0x20); // the first ones
        }
        let (mut low, mut high) = (0, self.count());
        while low < high {
            let middle = (low + high) / 2;
            match self.number(3 + middle).cmp(&code) {
                core::cmp::Ordering::Equal => return Some(middle),
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
            }
        }
        None
    }

    /// The number of its first row, for `row`: a square if it isn't there.
    fn glyph(&self, c: char) -> usize {
        let index = self
            .find(c)
            .or_else(|| self.find(crate::vga_buffer::lookalike(c)?))
            .or_else(|| self.find('■'))
            .unwrap_or(0);
        3 + self.count() + index * self.height()
    }
}

/// The screen. Its memory is reached through the map of physical memory,
/// which every address space has.
#[derive(Clone, Copy)]
pub struct Framebuffer {
    base: *mut u8,
    /// Bytes from one line of pixels to the next.
    pitch: usize,
    width: usize,
    height: usize,
    /// Whether red comes first in memory, rather than blue.
    red_first: bool,
    font: &'static Font,
}

// Only reached through the screen's lock.
unsafe impl Send for Framebuffer {}

fn write_register(register: u16, value: u16) {
    unsafe {
        Port::<u16>::new(INDEX_PORT).write(register);
        Port::<u16>::new(DATA_PORT).write(value);
    }
}

fn read_register(register: u16) -> u16 {
    unsafe {
        Port::<u16>::new(INDEX_PORT).write(register);
        Port::<u16>::new(DATA_PORT).read()
    }
}

impl Framebuffer {
    /// The screen the firmware set up, which the UEFI loader found.
    pub fn from_firmware(screen: &Screen) -> Option<Framebuffer> {
        let (width, height, pitch) = (screen.width as usize, screen.height as usize, screen.stride as usize * 4);
        // Room for what programs expect of a terminal, at least.
        if screen.base == 0 || screen.base % 8 != 0 || pitch % 8 != 0 || width < 640 || height < 400 || pitch < width * 4 {
            return None;
        }
        let size = (pitch * height) as u64;
        let base = memory::device_memory(screen.base, size)?;
        memory::set_write_combining(screen.base, size);
        let mut found = Framebuffer::new(base as *mut u8, pitch, width, height);
        found.red_first = screen.red_first != 0;
        crate::serial_println!("[fb]    the firmware's: {}x{}, {} columns and {} rows", width, height, found.columns(), found.rows());
        Some(found)
    }

    /// Find a display with the Bochs interface, and switch it from text to
    /// pixels. `None` leaves it in text mode.
    pub fn probe(devices: &[pci::Device]) -> Option<Framebuffer> {
        // 0xB0C0 to 0xB0C5, by version; all ones with nothing there.
        if read_register(REG_ID) & 0xFFF0 != 0xB0C0 {
            return None;
        }
        let (width, height) = MODE;
        let size = width * height * 4;
        let device = devices.iter().find(|d| d.class == 3)?;
        // The pixels are in its prefetchable memory (bit 3), as opposed to
        // registers.
        let bar = (0..6).find(|&i| device.bar(i) & 0b1001 == 0b1000)?;
        // (QEMU also has a register that says how much there is, but
        // VirtualBox uses that one for something else.)
        if device.bar_size(bar) < size as u64 {
            return None;
        }
        let phys = device.memory_bar(bar)?;
        device.enable(pci::COMMAND_MEMORY);
        let base = memory::device_memory(phys, size as u64)?;
        memory::set_write_combining(phys, size as u64);

        write_register(REG_ENABLE, 0);
        write_register(REG_WIDTH, width as u16);
        write_register(REG_HEIGHT, height as u16);
        write_register(REG_DEPTH, 32);
        write_register(REG_LINE_WIDTH, width as u16);
        write_register(REG_X_OFFSET, 0);
        write_register(REG_Y_OFFSET, 0);
        write_register(REG_ENABLE, ENABLE);
        let screen = Framebuffer::new(base as *mut u8, read_register(REG_LINE_WIDTH) as usize * 4, width, height);
        crate::serial_println!(
            "[fb]    {:04x}:{:04x}: {}x{}, {} columns and {} rows",
            device.vendor, device.device, width, height, screen.columns(), screen.rows()
        );
        Some(screen)
    }

    /// The pixels at `base`, `pitch` bytes to a line: both multiples of 8,
    /// as pixels are written two at a time.
    pub fn new(base: *mut u8, pitch: usize, width: usize, height: usize) -> Framebuffer {
        assert!(base as usize % 8 == 0 && pitch % 8 == 0);
        // Letters stay about the same size on a screen with more pixels.
        let font = if width >= 1600 { &LARGE } else { &SMALL };
        Framebuffer { base, pitch, width, height, red_first: false, font }
    }

    pub fn columns(&self) -> usize {
        self.width / self.font.width()
    }
    pub fn rows(&self) -> usize {
        self.height / self.font.height()
    }
    /// Its width and height in pixels.
    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// It, as a program can have it: None if its memory doesn't start on a
    /// page.
    pub fn for_programs(&self) -> Option<crate::display::Screen> {
        let address = self.base as u64 - memory::physical_memory_offset().as_u64();
        (address % 4096 == 0).then_some(crate::display::Screen {
            width: self.width as u32,
            height: self.height as u32,
            pitch: self.pitch as u32,
            red_first: self.red_first,
            address,
        })
    }

    /// Make it all black.
    pub fn clear(&self) {
        for line in 0..self.height {
            for pixel in 0..self.width {
                unsafe { (self.base.add(line * self.pitch) as *mut u32).add(pixel).write_volatile(0) };
            }
        }
    }

    /// Draw `cell` at `row` and `column`, which must be on the screen.
    pub fn draw(&self, row: usize, column: usize, cell: &Cell) {
        let (width, height) = (self.font.width(), self.font.height());
        assert!(row < self.rows() && column < self.columns());
        let (mut ink, mut paper) = (cell.foreground.pixel(), cell.background.pixel());
        if cell.style & STYLE_CURSOR != 0 {
            core::mem::swap(&mut ink, &mut paper);
        }
        if self.red_first {
            let swap = |pixel: u32| pixel.swap_bytes() >> 8;
            (ink, paper) = (swap(ink), swap(paper));
        }
        // Pixels go two at a time.
        let pair = |bits: u16| {
            let pixel = |on: bool| if on { ink as u64 } else { paper as u64 };
            pixel(bits & 0x8000 != 0) | pixel(bits & 0x4000 != 0) << 32
        };
        let pairs = [pair(0), pair(0x4000), pair(0x8000), pair(0xC000)];
        let glyph = self.font.glyph(cell.character);
        let underline = if cell.style & STYLE_UNDERLINE != 0 { height * 7 / 8 } else { height };
        let mut line = unsafe { self.base.add(row * height * self.pitch + column * width * 4) };
        for y in 0..height {
            let mut bits = if y == underline { 0xFFFF } else { self.font.number(glyph + y) };
            for x in 0..width / 2 {
                unsafe { (line as *mut u64).add(x).write_volatile(pairs[(bits >> 14) as usize]) };
                bits <<= 2;
            }
            line = unsafe { line.add(self.pitch) };
        }
    }
}

#[test_case]
fn test_drawing_cells() {
    use crate::vga_buffer::Colour;
    // Two cells of the small font across, one down.
    let mut pixels = [0x55_0000_0055u64; 9 * 16];
    let screen = Framebuffer::new(pixels.as_mut_ptr() as *mut u8, 18 * 4, 16, 16);
    assert_eq!((screen.columns(), screen.rows()), (2, 1));
    let (red, blue) = (Colour::rgb(200, 1, 2), Colour::rgb(3, 4, 250));
    let mut cell = Cell { character: '█', foreground: red, background: blue, style: 0 };
    let at = |x: usize, y: usize| unsafe { (screen.base as *const u32).add(y * 18 + x).read_volatile() };
    screen.draw(0, 1, &cell);
    assert_eq!((at(8, 0), at(15, 15)), (0xC80102, 0xC80102));
    assert_eq!((at(7, 0), at(16, 0)), (0x55, 0x55)); // nothing beside it
    cell.style = STYLE_CURSOR; // swapped
    screen.draw(0, 0, &cell);
    assert_eq!((at(0, 0), at(7, 15), at(8, 0)), (0x0304FA, 0x0304FA, 0xC80102));
    cell = Cell { character: ' ', style: STYLE_UNDERLINE, ..cell };
    screen.draw(0, 0, &cell);
    assert_eq!((at(0, 13), at(0, 14), at(7, 14), at(0, 15)), (0x0304FA, 0xC80102, 0xC80102, 0x0304FA));
    let other = Framebuffer { red_first: true, ..screen };
    other.draw(0, 0, &cell);
    assert_eq!((at(0, 13), at(0, 14)), (0xFA0403, 0x0201C8));
}

#[test_case]
fn test_font_lookup() {
    for font in [&SMALL, &LARGE] {
        assert_eq!(font.data.len(), 2 * (3 + font.count() * (1 + font.height())));
        for c in ['A', '~', 'é', 'Ж', '─', '⣿', '\u{E0B0}'] {
            assert_eq!(font.number(3 + font.find(c).unwrap()), c as u16);
        }
        assert_eq!(font.find('中'), None);
        assert_eq!(font.glyph('中'), font.glyph('■'));
        assert_eq!(font.glyph('⎽'), font.glyph('_'));
    }
}
