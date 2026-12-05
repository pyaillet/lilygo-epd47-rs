use alloc::{boxed::Box, vec, vec::Vec};
use core::iter::zip;

use esp_hal::{delay::Delay, peripherals};
use log::*;

use crate::{ed047tc1, waveform::DrawMode, Error, Result};

/// Display rotation, only 90° increments supported
#[derive(Clone, Copy, Default)]
pub enum DisplayRotation {
    /// No rotation
    #[default]
    Rotate0,
    /// Rotate by 90 degrees clockwise
    Rotate90,
    /// Rotate by 180 degrees clockwise
    Rotate180,
    /// Rotate 270 degrees clockwise
    Rotate270,
}

#[derive(Clone, Copy, Debug)]
pub struct Rectangle {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

const FRAME_SIZE: usize = (Display::WIDTH / 2) as usize * Display::HEIGHT as usize;

const FRAMEBUFFER_SIZE: usize = 2 * FRAME_SIZE;
const BYTES_PER_LINE: usize = Display::WIDTH as usize / 4;
const LINE_BYTES_4BPP: usize = Display::WIDTH as usize / 2;

pub struct Display<'a> {
    epd: ed047tc1::ED047TC1<'a>,
    skipping: u16,
    framebuffer: Box<[u8; FRAMEBUFFER_SIZE]>,
    rotation: DisplayRotation,
    flipped: bool,
    current_buffer_idx: usize,
    previous_buffer_idx: usize,
}

impl<'a> Display<'a> {
    /// Width of the screen.
    pub const WIDTH: u16 = 960;
    /// Height of the screen
    pub const HEIGHT: u16 = 540;
    /// Bounding Box of the screen.
    pub const BOUNDING_BOX: Rectangle = Rectangle {
        x: 0,
        y: 0,
        width: Self::WIDTH,
        height: Self::HEIGHT,
    };
    pub fn new(
        pins: ed047tc1::PinConfig<'a>,
        dma: peripherals::DMA_CH0<'a>,
        lcd_cam: peripherals::LCD_CAM<'a>,
        rmt: peripherals::RMT<'a>,
    ) -> Result<Self> {
        Ok(Display {
            epd: ed047tc1::ED047TC1::new(pins, dma, lcd_cam, rmt)?,
            skipping: 0,
            framebuffer: Box::new([0xFF; FRAMEBUFFER_SIZE]),
            rotation: DisplayRotation::default(),
            flipped: false,
            current_buffer_idx: 0,
            previous_buffer_idx: FRAME_SIZE,
        })
    }

    /// Set the rotation
    pub fn set_rotation(&mut self, rotation: DisplayRotation) {
        self.rotation = rotation;
    }

    /// Get rotation
    pub fn rotation(&self) -> DisplayRotation {
        self.rotation
    }

    /// Turn the display on.
    pub fn power_on(&mut self) {
        debug!("Display power on");
        self.epd.power_on()
    }

    /// Turn the display off.
    pub fn power_off(&mut self) {
        debug!("Display power off");
        self.epd.power_off()
    }

    /// Sets a single pixel in the framebuffer without updating the display.
    ///
    /// If the provided coordinates are outside the screen, this method returns
    /// [Error::OutOfBounds]. If the provided color is greater than 0x0F,
    /// this method returns [Error::InvalidColor].
    pub fn set_pixel(&mut self, x: u16, y: u16, color: u8) -> Result<()> {
        if x > Self::WIDTH || y > Self::HEIGHT {
            return Err(Error::OutOfBounds);
        }
        if color > 0x0F {
            return Err(Error::InvalidColor);
        }
        // Calculate the index in the framebuffer.
        let index: usize =
            x as usize / 2 + y as usize * (Self::WIDTH as usize / 2) + self.current_buffer_idx;
        let value = self.framebuffer[index];
        if x % 2 == 1 {
            self.framebuffer[index] = (value & 0x0F) | ((color << 4) & 0xF0);
        } else {
            self.framebuffer[index] = (value & 0xF0) | (color & 0x0F);
        }
        Ok(())
    }

    /// Fill the whole framebuffer with the same color.
    pub fn fill(&mut self, color: u8) -> Result<()> {
        debug!("display fill");
        if color > 0x0F {
            return Err(Error::InvalidColor);
        }
        self.framebuffer.fill(color << 4 | color);
        Ok(())
    }

    /// Flush updates the display with the contents of the framebuffer. The
    /// method clears the framebuffer. The provided mode should match the
    /// contents of your framebuffer.
    pub fn flush(&mut self) -> Result<()> {
        debug!("display flush");
        self.draw()?;
        self.flip_fb();
        Ok(())
    }

    /// Clears the screen.
    pub fn clear(&mut self) -> Result<()> {
        debug!("display clear");
        self.clear_area(Self::BOUNDING_BOX)
    }

    /// Performs the screen repair routine as described here
    /// https://github.com/Xinyuan-LilyGO/LilyGo-EPD47/blob/master/examples/screen_repair/screen_repair.ino
    pub fn repair(&mut self, delay: Delay) -> Result<()> {
        debug!("display repair");
        self.clear()?;
        for _ in 0..20 {
            self.push_pixels(Self::BOUNDING_BOX, 50, 0)?;
            delay.delay_millis(500);
        }
        self.clear()?;
        for _ in 0..40 {
            self.push_pixels(Self::BOUNDING_BOX, 50, 1)?;
            delay.delay_millis(500);
        }
        self.clear()
    }

    pub fn clear_area(&mut self, area: Rectangle) -> Result<()> {
        self.clear_cycles(area, 4, 50)
    }

    fn clear_cycles(&mut self, area: Rectangle, cycles: u16, cycle_time: u16) -> Result<()> {
        for _ in 0..cycles {
            for _ in 0..4 {
                self.push_pixels(area, cycle_time, 0)?;
            }
            for _ in 0..4 {
                self.push_pixels(area, cycle_time, 1)?;
            }
        }
        Ok(())
    }

    fn push_pixels(&mut self, area: Rectangle, time: u16, color: u16) -> Result<()> {
        let mut row = [0u8; BYTES_PER_LINE];

        for i in 0..area.width {
            let pos = i + area.x % 4;
            let mask = match color {
                1 => 0b10101010,
                _ => 0b01010101,
            } & (0b00000011 << (2 * (pos % 4)));
            row[(area.x / 4 + pos / 4) as usize] |= mask;
        }
        line_buffer_reorder(&mut row);
        self.epd.frame_start()?;

        for i in 0..Self::HEIGHT {
            // before are of interest: skip
            if i < area.y {
                self.row_skip(time)?;
                continue;
            }
            if i == area.y {
                self.epd.set_buffer(&row)?;
                self.row_write(time)?;
                continue;
            }
            if i >= area.y + area.height {
                self.row_skip(time)?;
                continue;
            }
            self.row_write(time)?;
        }
        self.row_write(time)?;
        self.epd.frame_end()?;

        Ok(())
    }

    fn row_skip(&mut self, output_time: u16) -> Result<()> {
        match self.skipping {
            0 => {
                self.epd.set_buffer(&[0u8; BYTES_PER_LINE])?;
                self.epd.output_row(output_time)?;
            }
            i if i < 2 => {
                self.epd.output_row(10)?;
            }
            _ => {
                self.epd.skip()?;
            }
        }
        self.skipping += 1;

        Ok(())
    }

    fn row_write(&mut self, output_time: u16) -> Result<()> {
        self.skipping = 0;
        self.epd.output_row(output_time)?;

        Ok(())
    }

    fn flip_fb(&mut self) {
        self.flipped = !self.flipped;
        if self.flipped {
            self.previous_buffer_idx = FRAME_SIZE;
            self.current_buffer_idx = 0;
        } else {
            self.previous_buffer_idx = 0;
            self.current_buffer_idx = FRAME_SIZE;
        }
        let starti = self.current_buffer_idx;
        let endi = starti + FRAME_SIZE;

        let fb: &mut [u8] = &mut self.framebuffer[starti..endi];
        fb.fill(0xFF);
    }

    fn draw(&mut self) -> Result<()> {
        let draw_mode: DrawMode<_> = DrawMode::<30>::GL16;
        for k in 0..draw_mode.times.len() {
            // start draw
            self.epd.frame_start()?;
            // build line
            for y in 0..Self::HEIGHT {
                let starti = y as usize * LINE_BYTES_4BPP + self.previous_buffer_idx;
                let endi = starti + LINE_BYTES_4BPP;

                let starto = y as usize * LINE_BYTES_4BPP + self.current_buffer_idx;
                let endo = starto + LINE_BYTES_4BPP;

                let inb = &self.framebuffer[starti..endi];
                let outb = &self.framebuffer[starto..endo];
                // draw
                let buf = prepare_dma_buffer(inb, outb, &draw_mode.data[k]);
                self.epd.set_buffer(buf.as_slice())?;
                self.epd.output_row(draw_mode.times[k])?;
            }
            if self.skipping == 0 {
                self.row_write(draw_mode.times[k])?;
            }
            self.epd.frame_end()?;
        }
        Ok(())
    }
}

fn line_buffer_reorder(data: &mut [u8]) {
    // Iterate over the data in chunks of 4 bytes (size of a u32)
    for chunk in data.chunks_exact_mut(4) {
        // Convert the 4-byte chunk to a u32, swap the high and low 16 bits, and
        // then write it back
        let val = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let swapped = (val >> 16) | ((val & 0x0000FFFF) << 16);
        chunk.copy_from_slice(&swapped.to_le_bytes());
    }
}

fn prepare_dma_buffer(inb: &[u8], outb: &[u8], conversion_lut: &[[u8; 4]; 16]) -> Vec<u8> {
    let mut epd_input = vec![0u8; BYTES_PER_LINE];

    for (j, (ochunk, ichunk)) in zip(outb.chunks(2), inb.chunks(2)).enumerate() {
        let ov1 = (ochunk[0] >> 4) & 0x0F;
        let ov2 = ochunk[0] & 0x0F;
        let ov3 = (ochunk[1] >> 4) & 0x0F;
        let ov4 = ochunk[1] & 0x0F;

        let iv1 = (ichunk[0] >> 4) & 0x0F;
        let iv2 = ichunk[0] & 0x0F;
        let iv3 = (ichunk[1] >> 4) & 0x0F;
        let iv4 = ichunk[1] & 0x0F;

        let ivh1 = iv1 / 4;
        let ivb1 = iv1 % 4;
        let ivh2 = iv2 / 4;
        let ivb2 = iv2 % 4;
        let ivh3 = iv3 / 4;
        let ivb3 = iv3 % 4;
        let ivh4 = iv4 / 4;
        let ivb4 = iv4 % 4;

        let b1 = (conversion_lut[ov1 as usize][ivh1 as usize] >> (2 * ivb1)) & 0x3;
        let b2 = (conversion_lut[ov2 as usize][ivh2 as usize] >> (2 * ivb2)) & 0x3;
        let b3 = (conversion_lut[ov3 as usize][ivh3 as usize] >> (2 * ivb3)) & 0x3;
        let b4 = (conversion_lut[ov4 as usize][ivh4 as usize] >> (2 * ivb4)) & 0x3;

        epd_input[j] = b2 | b1 << 2 | b4 << 4 | b3 << 6;
    }

    epd_input
}
