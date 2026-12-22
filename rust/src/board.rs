// SPDX-License-Identifier: MIT
//! Keys and LEDs: docs/SPEC.md §8. Stage 0 owns these and stage 1 calls them through the linker, so they keep their C
//! names and calling convention.
pub const KEY_PREV: u32 = 1;
pub const KEY_NEXT: u32 = 2;
pub const KEY_SELECT: u32 = 4;
pub const KEY_RECOVERY: u32 = 8;

// Stage 1 takes these from stage 0. So does a test that stands in for them (`import_board`).
#[cfg(any(stage1, import_board))]
unsafe extern "C" {
    pub safe fn board_init();
    pub safe fn board_keys() -> u32;
    pub safe fn board_hold(key: u32, ms: u32) -> bool;
    pub safe fn board_wait(ms: u32, leds: bool);
    pub safe fn board_restore();
}

#[cfg(not(any(stage1, import_board)))]
pub use own::*;

#[cfg(not(any(stage1, import_board)))]
mod own {
    use crate::Global;
    use crate::hw::{Reg, bit, gpio, sync_cpu};
    use crate::platform::{gpio_input, gpio_level, gpio_output, gpio_read, hal_delay_us};

    // The two stages are built for the same board. Only its wiring needs to fit in stage 0.
    const SMK: bool = cfg!(smk);
    const PHY: Reg = Reg::at::<0x16a0c>();
    /// The registers of a port that are saved and put back: 0, 8, 12, ..., 32.
    fn saved_offset(i: usize) -> u32 {
        if i == 0 { 0 } else { (i as u32 + 1) * 4 }
    }

    struct Board {
        saved: [[u32; 8]; 2],
        phy: u32,
        saved_valid: bool,
        phy_active: bool,
        led_phase: u32,
    }

    static BOARD: Global<Board> = Global::new(Board {
        saved: [[0; 8]; 2],
        phy: 0,
        saved_valid: false,
        phy_active: false,
        led_phase: 0,
    });

    /// Safety, for every use: these entries call nothing that comes back into this module.
    fn board() -> &'static mut Board {
        unsafe { BOARD.get() }
    }

    impl Board {
        fn shift(&self, word: u32) {
            // MSB first within each byte. The SMK-37 clocks its low byte first.
            let bits = if SMK { word.swap_bytes() } else { word };
            for n in (0..if SMK { 32 } else { 16 }).rev() {
                gpio_level(0, 4, bits & 1 << n != 0);
                gpio_level(0, 3, true);
                sync_cpu();
                gpio_level(0, 3, false);
            }
            gpio_level(0, 1, true);
            sync_cpu();
            gpio_level(0, 1, false);
        }

        fn dark(&self) {
            if SMK {
                if self.phy_active {
                    PHY.set(bit(17) | bit(18));
                }
            } else {
                gpio_level(0, 9, false);
                gpio_level(0, 10, false);
                gpio_level(7, 6, false);
                gpio_level(7, 9, false);
            }
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn board_init() {
        let b = board();
        b.led_phase = 0;
        b.phy_active = false;
        for (p, saved) in b.saved.iter_mut().enumerate() {
            let port = p as u32 * 7;
            for (i, slot) in saved.iter_mut().enumerate() {
                *slot = gpio(port, saved_offset(i)).read();
            }
        }
        if SMK {
            b.phy = PHY.read();
        }
        b.saved_valid = true;
        // Drive the shift register, then PA0 on SMK-37 or the FM-1 matrix enable on PA2.
        for pin in [1u8, 3, 4, if SMK { 0 } else { 2 }] {
            gpio_output(0, pin as u32, false);
        }
        if SMK {
            gpio_input(7, 8, true, false);
        } else {
            gpio_input(0, 6, true, false);
            gpio_input(0, 8, true, false);
            for (port, pin) in [(0u8, 9u8), (0, 10), (7, 6), (7, 9)] {
                gpio_output(port as u32, pin as u32, false);
            }
        }
        b.dark();
        b.shift(u32::MAX);
    }

    const FM_WORDS: [u16; 4] = [0xf7fe, 0xeffd, 0xfbff, 0xff7f];

    #[unsafe(no_mangle)]
    pub extern "C" fn board_keys() -> u32 {
        const SMK_BITS: [u8; 4] = [16, 28, 24, 27];
        let b = board();
        let mut keys = 0;
        b.dark();
        for i in 0..4 {
            b.shift(if SMK {
                !bit(SMK_BITS[i] as u32)
            } else {
                FM_WORDS[i] as u32
            });
            hal_delay_us(10);
            let (port, pin) = if SMK {
                (7, 8)
            } else {
                (0, if i < 2 { 8 } else { 6 })
            };
            if !gpio_read(port, pin) {
                keys |= 1 << i;
            }
        }
        b.shift(u32::MAX);
        keys
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn board_wait(ms: u32, leds: bool) {
        let b = board();
        for _ in 0..ms {
            b.dark();
            if leds {
                let phase = b.led_phase;
                b.led_phase = phase.wrapping_add(1);
                if SMK {
                    if !b.phy_active {
                        PHY.set(0x1000f | bit(17) | bit(18));
                        b.phy_active = true;
                    }
                    let group = phase & 1 != 0;
                    b.shift(!if group { bit(0) | bit(12) } else { bit(0) });
                    PHY.clear(bit(if group { 18 } else { 17 }));
                } else {
                    let p = phase % 3;
                    b.shift(FM_WORDS[p as usize] as u32);
                    let (port, pin) = if p == 2 { (0, 10) } else { (7, 9) };
                    gpio_level(port, pin, true);
                }
            }
            hal_delay_us(1000);
        }
        b.dark();
        b.shift(u32::MAX);
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn board_hold(key: u32, ms: u32) -> bool {
        if board_keys() & key == 0 {
            return false;
        }
        let (mut missing, mut elapsed) = (0, 0);
        while elapsed < ms {
            board_wait(20, false);
            if board_keys() & key != 0 {
                missing = 0;
            } else {
                missing += 1;
                if missing >= 2 {
                    return false;
                }
            }
            elapsed += 20;
        }
        true
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn board_restore() {
        let b = board();
        if !b.saved_valid {
            return;
        }
        b.dark();
        b.shift(u32::MAX);
        for (p, saved) in b.saved.iter().enumerate() {
            let port = p as u32 * 7;
            for (i, &value) in saved.iter().enumerate() {
                gpio(port, saved_offset(i)).write(value);
            }
        }
        if SMK && b.phy_active {
            PHY.write(b.phy);
        }
        b.phy_active = false;
        b.saved_valid = false;
    }
}
