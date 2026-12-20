// SPDX-License-Identifier: MIT
//! SD mod, stage 1: load /MBOOT/MENU.BIN from a FAT32 or exFAT card into RAM and call it.
//!
//! The card shares the panel's SPI1, with DO on the panel's D/C and CS = NOT the panel's CS (an inverter), so the card
//! is selected while that's high. FM-1: CLK PC9, DI PC10, DO PC8, CS = NOT PC7. SMK-37: CLK PB6, DI PB7, DO PB5,
//! CS = NOT PC8. A session first sends the panel a NOP, so the bytes clocked while the card is deselected are ignored,
//! then turns D/C into SPI1's DI and SPI1 to separate DI/DO.
//!
//! /MBOOT/MENU.BIN is a flat image linked for `STAGE2_ADDRESS`, entry at its first byte, at most `STAGE2_MAX` bytes,
//! ending in an 8-byte trailer: "STG2", CRC16 (little endian) of everything before the trailer, two zero bytes. It is
//! called with the LSB clock in MHz and may return.
use crate::formats::{crc16, le16, le32};
use crate::hw::{Reg, Text, bit, sync_cpu};
use crate::platform::{gpio_input, gpio_level, gpio_output, hal_delay_us};
use crate::{Global, text};

pub const STAGE2_ADDRESS: usize = 0x01c2_8000;
pub const STAGE2_MAX: u32 = 0x8000;
const SPI1_CON: Reg = Reg::at::<0x11d00>();
const SPI1_BAUD: Reg = SPI1_CON.add(4);
const SPI1_BUF: Reg = SPI1_CON.add(8);
const CS: (u32, u32) = if cfg!(smk) { (2, 8) } else { (2, 7) };
const DO: (u32, u32) = if cfg!(smk) { (1, 5) } else { (2, 8) };
const NO_MENU: Text = text!("NO /MBOOT/MENU.BIN");
const READ_ERROR: Text = text!("SD READ ERROR");
const INVALID: Text = text!("SD UNSUPPORTED");
const BAD_MENU: Text = text!("BAD MENU.BIN");
type Block = [u8; 512];

#[repr(align(4))]
struct Card {
    block: Block,
    /// High capacity: addressed by sector.
    hc: bool,
    exfat: bool,
    clusters: u32,
    fat_lba: u32,
    data_lba: u32,
    /// Sectors in a cluster.
    spc: u32,
}

static CARD: Global<Card> = Global::new(Card {
    block: [0; 512],
    hc: false,
    exfat: false,
    clusters: 0,
    fat_lba: 0,
    data_lba: 0,
    spc: 0,
});

fn x(b: u8) -> u8 {
    SPI1_CON.set(bit(14));
    SPI1_BUF.write(b as u32);
    sync_cpu();
    let mut n = 0;
    while n < 400_000 && SPI1_CON.read() & bit(15) == 0 {
        n += 1;
    }
    SPI1_BUF.read() as u8
}

fn select(on: bool) {
    gpio_level(CS.0, CS.1, on);
}

fn cmd(c: u8, a: u32) -> u8 {
    select(false);
    x(0xff);
    select(true);
    x(0xff);
    x(0x40 | c);
    for b in a.to_be_bytes() {
        x(b);
    }
    x(match c {
        0 => 0x95,
        8 => 0x87,
        _ => 1,
    });
    let mut r = 0xff;
    for _ in 0..16 {
        r = x(0xff);
        if r & 0x80 == 0 {
            break;
        }
    }
    r
}

fn rd(hc: bool, lba: u32, p: &mut Block) -> bool {
    let mut ok = false;
    if cmd(17, if hc { lba } else { lba << 9 }) == 0 {
        let (mut r, mut i) = (x(0xff), 0);
        while r == 0xff && i < 99_999 {
            r = x(0xff);
            i += 1;
        }
        if r == 0xfe {
            for b in p {
                *b = x(0xff);
            }
            x(0xff);
            x(0xff);
            ok = true;
        }
    }
    select(false);
    ok
}

#[derive(Copy, Clone)]
struct Stream {
    cluster: u32,
    size: u32,
    contiguous: bool,
}

fn exfat(b: &Block) -> bool {
    b[3..11] == *b"EXFAT   "
}

fn checksum(mut sum: u16, bytes: &[u8]) -> u16 {
    for &byte in bytes {
        sum = sum.rotate_right(1).wrapping_add(byte as u16);
    }
    sum
}

impl Card {
    fn init(&mut self) -> bool {
        select(false);
        for _ in 0..10 {
            x(0xff);
        }
        let mut r = 0;
        for _ in 0..20 {
            r = cmd(0, 0);
            if r == 1 {
                break;
            }
        }
        if r != 1 {
            return false;
        }
        let v2 = cmd(8, 0x1aa) == 1;
        for _ in 0..4 {
            x(0xff);
        }
        for _ in 0..1000 {
            cmd(55, 0);
            r = cmd(41, if v2 { bit(30) } else { 0 });
            if r == 0 {
                break;
            }
            if !hal_delay_us(1000) {
                return false;
            }
        }
        self.hc = false;
        if r == 0 && v2 && cmd(58, 0) == 0 {
            self.hc = x(0xff) & 0x40 != 0;
            x(0xff);
            x(0xff);
            x(0xff);
        }
        r == 0
    }

    fn read_cluster_sector(&mut self, c: u32, s: u32) -> bool {
        rd(
            self.hc,
            self.data_lba + (c - 2) * self.spc + s,
            &mut self.block,
        )
    }

    fn cluster_ok(&self, c: u32) -> bool {
        c.wrapping_sub(2) < self.clusters
    }

    fn next(&mut self, c: u32, contiguous: bool) -> Option<u32> {
        if contiguous {
            return Some(c + 1);
        }
        if !rd(self.hc, self.fat_lba + c / 128, &mut self.block) {
            return None;
        }
        let at = (c % 128 * 4) as usize;
        let value = le32(&self.block, at);
        Some(if self.exfat {
            value
        } else {
            value & 0x0fff_ffff
        })
    }

    fn find(&mut self, file: bool, found: &mut Stream) -> Option<Text> {
        let Stream {
            mut cluster,
            size,
            contiguous,
        } = *found;
        let name = if file { b"MENU    BIN" } else { b"MBOOT      " };
        let kind = if file { 0 } else { 0x10 };
        let long: &[u8] = if file { b"MENU.BIN" } else { b"MBOOT" };
        // exFAT directory entry sets can cross both sector and cluster boundaries.
        let (mut state, mut expected, mut sum) = (0, 0, 0);
        let mut left = size / 512;
        while self.cluster_ok(cluster) {
            for s in 0..self.spc {
                if self.exfat {
                    if left == 0 {
                        return Some(NO_MENU);
                    }
                    left -= 1;
                }
                if !self.read_cluster_sector(cluster, s) {
                    return Some(READ_ERROR);
                }
                for e in self.block.as_chunks::<32>().0 {
                    if e[0] == 0 {
                        return Some(NO_MENU);
                    }
                    if !self.exfat {
                        if e[..11] == *name && e[11] & 0x18 == kind {
                            found.cluster = le16(e, 26) as u32 | (le16(e, 20) as u32) << 16;
                            found.size = le32(e, 28);
                            return None;
                        }
                    } else if e[0] == 0x85 && e[1] == 2 && e[4] & 0x10 == kind {
                        expected = le16(e, 2);
                        sum = checksum(checksum(0, &e[..2]), &e[4..]);
                        state = 1;
                    } else if state == 1
                        && e[0] == 0xc0
                        && e[3] as usize == long.len()
                        && e[1] & 1 != 0
                        && le32(e, 28) == 0
                        && le32(e, 12) == 0
                        && le32(e, 8) == le32(e, 24)
                    {
                        found.cluster = le32(e, 20);
                        found.size = le32(e, 24);
                        found.contiguous = e[1] & 2 != 0;
                        sum = checksum(sum, e);
                        state = 2;
                    } else {
                        if state == 2
                            && e[0] == 0xc1
                            && e[1] & 3 == 0 // File name entries have no allocation.
                            && checksum(sum, e) == expected
                            && long.iter().enumerate().all(|(i, &b)| {
                                le16(e, 2 + i * 2) == b as u16
                                    || (b != b'.' && le16(e, 2 + i * 2) == (b + 32) as u16)
                            })
                        {
                            return None;
                        }
                        state = 0;
                    }
                }
            }
            if self.exfat && left == 0 {
                return Some(NO_MENU);
            }
            let Some(next) = self.next(cluster, contiguous) else {
                return Some(READ_ERROR);
            };
            cluster = next;
        }
        Some(NO_MENU)
    }

    // Check the main boot region. Sector 0 is already in the buffer.
    fn check_boot_region(&mut self, base: u32) -> Option<Text> {
        let mut sum = 0u32;
        for sector in 0..11 {
            for (i, &b) in self.block.iter().enumerate() {
                if sector != 0 || !matches!(i, 106 | 107 | 112) {
                    sum = sum.rotate_right(1).wrapping_add(b as u32);
                }
            }
            if !rd(self.hc, base + sector + 1, &mut self.block) {
                return Some(READ_ERROR);
            }
        }
        for word in self.block.as_chunks::<4>().0 {
            if u32::from_le_bytes(*word) != sum {
                return Some(INVALID);
            }
        }
        None
    }

    fn load(&mut self) -> Option<Text> {
        let mut base = 0;
        if !rd(self.hc, 0, &mut self.block) || le16(&self.block, 510) != 0xaa55 {
            return Some(text!("NO SD CARD"));
        }
        if le16(&self.block, 11) != 512 && !exfat(&self.block) {
            base = le32(&self.block, 454);
            if !rd(self.hc, base, &mut self.block) {
                return Some(READ_ERROR);
            }
        }
        let b = &self.block;
        self.exfat = exfat(b);
        let root;
        if self.exfat {
            let fat = le32(b, 80);
            let length = le32(b, 84);
            let heap = le32(b, 88);
            let sectors = le32(b, 72);
            self.clusters = le32(b, 92);
            root = le32(b, 96);
            if b[105] != 1
                || b[108] != 9
                || b[109] > 16
                || b[110] != 1
                || le16(b, 510) != 0xaa55
                || le32(b, 76) != 0
                || fat < 24
                || fat >= heap
                || heap >= sectors
                || sectors - 1 > u32::MAX - base
                || length > heap - fat
                || length <= (self.clusters.wrapping_add(1) / 128)
                || self.clusters > (sectors - heap) >> b[109]
                || !self.cluster_ok(root)
            {
                return Some(INVALID);
            }
            self.spc = 1 << b[109];
            self.fat_lba = base + fat;
            self.data_lba = base + heap;
            if let Some(error) = self.check_boot_region(base) {
                return Some(error);
            }
        } else {
            if le16(b, 11) != 512 || le16(b, 17) != 0 || b[13] == 0 {
                return Some(INVALID);
            }
            self.spc = b[13] as u32;
            self.fat_lba = base + le16(b, 14) as u32;
            self.data_lba = self.fat_lba + (b[16] as u32) * le32(b, 36);
            self.clusters = 0x0fff_fff8 - 2;
            root = le32(b, 44);
        }
        let mut found = Stream {
            cluster: root,
            size: 256 << 20,
            contiguous: false,
        };
        let error = self
            .find(false, &mut found)
            .or_else(|| self.find(true, &mut found));
        if error.is_some() {
            return error;
        }
        let Stream {
            cluster: mut c,
            size,
            contiguous,
        } = found;
        if !(16..=STAGE2_MAX).contains(&size) {
            return Some(BAD_MENU);
        }
        // Safety: this RAM is the image's to load into (§11.5), in whole sectors.
        let image = unsafe {
            core::slice::from_raw_parts_mut(
                STAGE2_ADDRESS as *mut u8,
                size.next_multiple_of(512) as usize,
            )
        };
        let mut blocks = image.as_chunks_mut::<512>().0.iter_mut();
        'file: loop {
            if !self.cluster_ok(c) {
                return Some(BAD_MENU);
            }
            for s in 0..self.spc {
                let Some(block) = blocks.next() else {
                    break 'file;
                };
                if !rd(self.hc, self.data_lba + (c - 2) * self.spc + s, block) {
                    return Some(READ_ERROR);
                }
            }
            if blocks.len() == 0 {
                break;
            }
            let Some(next) = self.next(c, contiguous) else {
                return Some(READ_ERROR);
            };
            c = next;
        }
        let (body, trailer) = image[..size as usize].split_at(size as usize - 8);
        let trailer: &[u8; 8] = trailer.try_into().unwrap();
        if trailer[..4] != *b"STG2" || le16(trailer, 4) != crc16(0, body) {
            return Some(BAD_MENU);
        }
        None
    }
}

fn session_open(lsb_mhz: u32) {
    // Panel NOP (D/C low, CS low), then D/C as the card's DO, SPI1 separate DI/DO at ~400 kHz.
    gpio_level(DO.0, DO.1, false);
    select(false);
    SPI1_CON.write(0x4021);
    x(0);
    gpio_input(DO.0, DO.1, true, false);
    SPI1_CON.write(0x4029);
    SPI1_BAUD.write(lsb_mhz * 5 / 2 - 1);
}

fn session_close() {
    select(false);
    x(0xff);
    SPI1_CON.write(0x4021);
    SPI1_BAUD.write(4);
    gpio_output(DO.0, DO.1, true);
}

/// Whether a card answers (there is no card-detect line).
pub fn sd_probe(lsb_mhz: u32) -> bool {
    // Safety: the card's state is used only inside these two entries, which call nothing that comes back.
    let card = unsafe { CARD.get() };
    session_open(lsb_mhz);
    let found = card.init();
    session_close();
    found
}

/// Loads and calls /MBOOT/MENU.BIN; None when stage 2 returned, else what failed (for the menu).
pub fn sd_stage2(lsb_mhz: u32) -> Option<Text> {
    let card = unsafe { CARD.get() };
    session_open(lsb_mhz);
    let mut error = Some(text!("NO SD CARD"));
    if card.init() {
        SPI1_BAUD.write(lsb_mhz / 4 - 1);
        error = card.load();
    }
    session_close();
    if error.is_some() {
        return error;
    }
    sync_cpu();
    #[cfg(not(platform_sim))]
    unsafe {
        core::mem::transmute::<usize, extern "C" fn(u32)>(STAGE2_ADDRESS)(lsb_mhz)
    }
    None
}

/// For the card's test (rust/tests/sdboot.rs), which drives the two halves by themselves.
#[cfg(sdboot_test)]
pub mod test {
    use super::*;

    pub fn sd_test_init() -> bool {
        unsafe { CARD.get() }.init()
    }

    pub fn sd_test_load() -> Option<Text> {
        unsafe { CARD.get() }.load()
    }
}
