// Port of scsu.c from FMP Tools, Copyright (c) 2020 Evan Miller. MIT License.
//! SCSU (Unicode Technical Standard #6) decoder, with the same quirks as
//! fmptools: tab becomes space, CR/VT/LF become LF, and output stops when the
//! byte budget runs out.

const SQ0: u8 = 0x01;
const SQ7: u8 = 0x08;
const SDX: u8 = 0x0B;
const SQU: u8 = 0x0E;
const SCU: u8 = 0x0F;
const SC0: u8 = 0x10;
const SC7: u8 = 0x17;
const SD0: u8 = 0x18;
const SD7: u8 = 0x1F;
const UC0: u8 = 0xE0;
const UC7: u8 = 0xE7;
const UD0: u8 = 0xE8;
const UD7: u8 = 0xEF;
const UQU: u8 = 0xF0;
const UDX: u8 = 0xF1;

const STATIC_WINDOWS: [u32; 8] = [0x0000, 0x0080, 0x0100, 0x0300, 0x2000, 0x2080, 0x2100, 0x3000];
const DYNAMIC_WINDOWS: [u32; 8] = [0x0080, 0x00C0, 0x0400, 0x0600, 0x0900, 0x3040, 0x30A0, 0xFF00];

fn offset_table(x: u8) -> u32 {
    let x32 = x as u32;
    if x > 0 && x < 0x68 {
        x32 * 0x80
    } else if x < 0xA8 {
        x32 * 0x80 + 0xAC00
    } else {
        match x {
            0xF9 => 0xC0,
            0xFA => 0x0250,
            0xFB => 0x0370,
            0xFC => 0x0530,
            0xFD => 0x3040,
            0xFE => 0x30A0,
            0xFF => 0xFF60,
            _ => 0,
        }
    }
}

fn extended_offset(h: u8, l: u8) -> u32 {
    0x10000 + 0x80 * ((((h & 0x1F) as u32) << 8) + l as u32)
}

/// Decode `src` and append UTF-8 to `out`, writing at most `budget` bytes.
/// Returns the number of bytes written.
pub fn decode(src: &[u8], xor: u8, out: &mut Vec<u8>, budget: usize) -> usize {
    let mut dynw = DYNAMIC_WINDOWS;
    let mut i = 0usize;
    let n = src.len();
    let mut left = budget;
    let mut shift: u8 = 0;
    let mut unicode = false;
    let mut high: u32 = 0;
    let mut active: usize = 0;
    let mut last_u: u32 = 0;
    let start = out.len();
    out.reserve(n.min(budget));
    while i < n && left > 0 {
        // fast path: printable ASCII outside of Unicode and quote modes
        if !unicode && shift == 0 {
            let run = src[i..].iter().take(left).take_while(|&&b| matches!(b ^ xor, 0x20..=0x7F)).count();
            if run > 0 {
                out.extend(src[i..i + run].iter().map(|b| b ^ xor));
                i += run;
                left -= run;
                last_u = (src[i - 1] ^ xor) as u32;
                high = 0;
                continue;
            }
        }
        let c = src[i] ^ xor;
        i += 1;
        let rem = n - i;
        let u: u32;
        if unicode {
            if c == UQU {
                if rem >= 2 {
                    u = (((src[i] ^ xor) as u32) << 8) + (src[i + 1] ^ xor) as u32;
                    i += 2;
                } else {
                    break;
                }
            } else if (UC0..=UC7).contains(&c) {
                active = (c - UC0) as usize;
                unicode = false;
                continue;
            } else if (UD0..=UD7).contains(&c) {
                if rem >= 1 {
                    active = (c - UD0) as usize;
                    dynw[active] = offset_table(src[i] ^ xor);
                    i += 1;
                    unicode = false;
                    continue;
                } else {
                    break;
                }
            } else if c == UDX {
                if rem >= 2 {
                    active = (((src[i] ^ xor) & 0xE0) >> 5) as usize;
                    dynw[active] = extended_offset(src[i] ^ xor, src[i + 1] ^ xor);
                    i += 2;
                    unicode = false;
                    continue;
                } else {
                    break;
                }
            } else if rem >= 1 {
                u = ((c as u32) << 8) + (src[i] ^ xor) as u32;
                i += 1;
            } else {
                break;
            }
        } else if shift != 0 {
            let w = (shift - SQ0) as usize;
            u = if c < 0x80 { STATIC_WINDOWS[w] + c as u32 } else { dynw[w] + (c as u32 - 0x80) };
            shift = 0;
        } else if c == SCU {
            unicode = true;
            continue;
        } else if c == SQU {
            if rem >= 2 {
                u = (((src[i] ^ xor) as u32) << 8) + (src[i + 1] ^ xor) as u32;
                i += 2;
            } else {
                break;
            }
        } else if (SQ0..=SQ7).contains(&c) {
            shift = c;
            continue;
        } else if (SC0..=SC7).contains(&c) {
            active = (c - SC0) as usize;
            continue;
        } else if (SD0..=SD7).contains(&c) {
            if rem >= 1 {
                active = (c - SD0) as usize;
                dynw[active] = offset_table(src[i] ^ xor);
                i += 1;
                continue;
            } else {
                break;
            }
        } else if c == SDX {
            if rem >= 2 {
                active = (((src[i] ^ xor) & 0xE0) >> 5) as usize;
                dynw[active] = extended_offset(src[i] ^ xor, src[i + 1] ^ xor);
                i += 2;
                continue;
            } else {
                break;
            }
        } else if c == 0x09 {
            u = b' ' as u32;
        } else if c == 0x0A && last_u == 0x0D {
            last_u = c as u32;
            continue;
        } else if c == 0x0A || c == 0x0B || c == 0x0D {
            u = b'\n' as u32;
        } else if (0x20..=0x7F).contains(&c) {
            u = c as u32;
        } else if c >= 0x80 {
            u = dynw[active] + (c as u32 - 0x80);
        } else {
            u = 0xFFFD;
        }

        let mut u = u;
        if (0xDC00..=0xDFFF).contains(&u) {
            u = 0x10000 + (high << 10) + (u & 0x3FF);
        } else if (0xD800..=0xDBFF).contains(&u) {
            high = u & 0x3FF;
            continue;
        }
        high = 0;

        if u >= 0x10000 {
            if left < 4 {
                break;
            }
            out.extend_from_slice(&[
                0xF0 | ((u & 0x1C0000) >> 18) as u8,
                0x80 | ((u & 0x03F000) >> 12) as u8,
                0x80 | ((u & 0x000FC0) >> 6) as u8,
                0x80 | (u & 0x3F) as u8,
            ]);
            left -= 4;
        } else if u >= 0x0800 {
            if left < 3 {
                break;
            }
            out.extend_from_slice(&[
                0xE0 | ((u & 0xF000) >> 12) as u8,
                0x80 | ((u & 0x0FC0) >> 6) as u8,
                0x80 | (u & 0x3F) as u8,
            ]);
            left -= 3;
        } else if u >= 0x80 {
            if left < 2 {
                break;
            }
            out.extend_from_slice(&[0xC0 | ((u & 0x07C0) >> 6) as u8, 0x80 | (u & 0x3F) as u8]);
            left -= 2;
        } else if u > 0 {
            out.push((u & 0x7F) as u8);
            left -= 1;
        }
        last_u = u;
    }
    out.len() - start
}

/// fmptools `convert()`: XOR with the mask, drop leading spaces, decode SCSU
/// into a buffer of `dst_len` bytes that must also hold a terminating NUL.
pub fn convert(xor: u8, src: &[u8], out: &mut Vec<u8>, dst_len: usize) {
    let skip = src.iter().take_while(|&&b| b ^ xor == b' ').count();
    let start = out.len();
    let written = decode(&src[skip..], xor, out, dst_len);
    if written == dst_len && dst_len > 0 {
        out.truncate(start + dst_len - 1);
    }
}
