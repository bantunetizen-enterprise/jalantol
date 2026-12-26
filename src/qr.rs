//! Minimal offline QR code encoder (ISO/IEC 18004, Versions 1–5, ECC-L, Byte mode)
//! rendered as compact Unicode half-blocks for terminal output (`jalantol serve --qr`).

/// Encodes `text` as a QR matrix (`true` = dark module). Returns `None` if `text`
/// exceeds Version 5 ECC-L capacity (106 bytes).
pub fn matrix(text: &str) -> Option<Vec<Vec<bool>>> {
    let bytes = text.as_bytes();
    // (size, data_codewords, ec_codewords, alignment_center)
    const SPECS: [(usize, usize, usize, usize); 5] = [
        (21, 19, 7, 0),
        (25, 34, 10, 18),
        (29, 55, 15, 22),
        (33, 80, 20, 26),
        (37, 108, 26, 30),
    ];
    let (n, data_cw, ec_cw, align) = SPECS
        .iter()
        .copied()
        .find(|&(_, dc, _, _)| bytes.len() <= dc - 2)?;

    // GF(256) tables with primitive polynomial 0x11d.
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x = 1u16;
    for (i, slot) in exp.iter_mut().enumerate().take(255) {
        *slot = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 256 != 0 {
            x ^= 0x11d;
        }
    }
    for i in 255..512 {
        exp[i] = exp[i - 255];
    }
    let mul = |a: u8, b: u8| -> u8 {
        if a != 0 && b != 0 {
            exp[log[a as usize] as usize + log[b as usize] as usize]
        } else {
            0
        }
    };

    // Byte mode (0100), 8-bit length, payload, terminator, pad.
    let mut bits = Vec::with_capacity(data_cw * 8);
    let mut push = |val: u32, len: usize| {
        for i in (0..len).rev() {
            bits.push(((val >> i) & 1) as u8);
        }
    };
    push(0b0100, 4);
    push(bytes.len() as u32, 8);
    for &b in bytes {
        push(u32::from(b), 8);
    }
    for _ in 0..4 {
        if bits.len() < data_cw * 8 {
            bits.push(0);
        }
    }
    while !bits.len().is_multiple_of(8) {
        bits.push(0);
    }
    let mut data: Vec<u8> = bits
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| c.iter().fold(0u8, |acc, &b| (acc << 1) | b))
        .collect();
    for i in 0.. {
        if data.len() >= data_cw {
            break;
        }
        data.push(if i % 2 == 1 { 0x11 } else { 0xec });
    }

    // Reed-Solomon generator polynomial and remainder.
    let mut poly = vec![1u8];
    for &e in exp.iter().take(ec_cw) {
        let mut next = vec![0u8; poly.len() + 1];
        for (j, &g) in poly.iter().enumerate() {
            next[j] ^= g;
            next[j + 1] ^= mul(g, e);
        }
        poly = next;
    }
    let mut rem = vec![0u8; ec_cw];
    for &b in &data {
        let f = b ^ rem.remove(0);
        rem.push(0);
        for j in 0..ec_cw {
            rem[j] ^= mul(poly[j + 1], f);
        }
    }
    let mut codewords = data;
    codewords.extend(rem);

    let mut m = vec![vec![false; n]; n];
    let mut reserved = vec![vec![false; n]; n];
    let set = |m: &mut [Vec<bool>],
               reserved: &mut [Vec<bool>],
               r: isize,
               c: isize,
               v: bool,
               is_fn: bool| {
        if r >= 0 && (r as usize) < n && c >= 0 && (c as usize) < n {
            m[r as usize][c as usize] = v;
            if is_fn {
                reserved[r as usize][c as usize] = true;
            }
        }
    };
    let finder = |m: &mut [Vec<bool>], reserved: &mut [Vec<bool>], r: isize, c: isize| {
        for dr in -1..=7 {
            for dc in -1..=7 {
                let inside = (0..=6).contains(&dr) && (0..=6).contains(&dc);
                let dark = inside
                    && (dr == 0
                        || dr == 6
                        || dc == 0
                        || dc == 6
                        || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                set(m, reserved, r + dr, c + dc, dark, true);
            }
        }
    };
    finder(&mut m, &mut reserved, 0, 0);
    finder(&mut m, &mut reserved, 0, (n - 7) as isize);
    finder(&mut m, &mut reserved, (n - 7) as isize, 0);
    for i in 8..(n - 8) {
        set(&mut m, &mut reserved, 6, i as isize, i % 2 == 0, true);
        set(&mut m, &mut reserved, i as isize, 6, i % 2 == 0, true);
    }
    if align != 0 {
        let a = align as isize;
        for dr in -2..=2 {
            for dc in -2..=2 {
                set(
                    &mut m,
                    &mut reserved,
                    a + dr,
                    a + dc,
                    dr.abs().max(dc.abs()) != 1,
                    true,
                );
            }
        }
    }
    for i in 0..9 {
        if i != 6 {
            set(&mut m, &mut reserved, 8, i, false, true);
            set(&mut m, &mut reserved, i, 8, false, true);
        }
    }
    for i in 0..8 {
        set(&mut m, &mut reserved, 8, (n - 1 - i) as isize, false, true);
        set(&mut m, &mut reserved, (n - 1 - i) as isize, 8, false, true);
    }
    set(&mut m, &mut reserved, (n - 8) as isize, 8, true, true);

    // Data bits in 2-column zig-zag with Mask 0 ((r + c) % 2 == 0).
    let mut bi = 0usize;
    let mut col = (n - 1) as isize;
    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        let up = ((col + 1) & 2) == 0;
        for i in 0..n {
            let r = if up { n - 1 - i } else { i };
            for c in [col as usize, (col - 1) as usize] {
                if reserved[r][c] {
                    continue;
                }
                let bit = if bi < codewords.len() * 8 {
                    (codewords[bi >> 3] >> (7 - (bi & 7))) & 1 == 1
                } else {
                    false
                };
                bi += 1;
                m[r][c] = bit ^ ((r + c).is_multiple_of(2));
            }
        }
        col -= 2;
    }

    // Format info for ECC-L (01), Mask 0 (000): 0x77c4 (15 bits, MSB first).
    let fmt: u16 = 0x77c4;
    let coords_a = [
        (8, 0),
        (8, 1),
        (8, 2),
        (8, 3),
        (8, 4),
        (8, 5),
        (8, 7),
        (8, 8),
        (7, 8),
        (5, 8),
        (4, 8),
        (3, 8),
        (2, 8),
        (1, 8),
        (0, 8),
    ];
    let coords_b = [
        (n - 1, 8),
        (n - 2, 8),
        (n - 3, 8),
        (n - 4, 8),
        (n - 5, 8),
        (n - 6, 8),
        (n - 7, 8),
        (8, n - 8),
        (8, n - 7),
        (8, n - 6),
        (8, n - 5),
        (8, n - 4),
        (8, n - 3),
        (8, n - 2),
        (8, n - 1),
    ];
    for i in 0..15 {
        let v = ((fmt >> (14 - i)) & 1) == 1;
        m[coords_a[i].0][coords_a[i].1] = v;
        m[coords_b[i].0][coords_b[i].1] = v;
    }
    Some(m)
}

/// Renders a QR code using Unicode half-blocks (2 rows per terminal line) with
/// a 2-module white quiet zone, suitable for dark or light terminals.
pub fn terminal(text: &str) -> Option<String> {
    let m = matrix(text)?;
    let n = m.len();
    let q = 2usize;
    let total = n + q * 2;
    let dark = |r: usize, c: usize| -> bool {
        if r < q || c < q || r >= q + n || c >= q + n {
            false
        } else {
            m[r - q][c - q]
        }
    };
    let mut out = String::new();
    let mut r = 0;
    while r < total {
        for c in 0..total {
            let top = dark(r, c);
            let bot = r + 1 < total && dark(r + 1, c);
            // Invert visually so light quiet zone is bright (█) on dark terminals.
            out.push(match (top, bot) {
                (false, false) => '█',
                (false, true) => '▀',
                (true, false) => '▄',
                (true, true) => ' ',
            });
        }
        out.push('\n');
        r += 2;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_share_url_into_valid_square_matrix() {
        let m = matrix("http://100.64.0.10:7433/").unwrap();
        assert_eq!(m.len(), 25); // Version 2 (24 bytes)
        assert!(m.iter().all(|row| row.len() == 25));
        // Top-left finder pattern corner must be dark.
        assert!(m[0][0] && m[0][6] && m[6][0] && m[3][3]);
        assert!(!m[1][1]);
        let rendered = terminal("http://100.64.0.10:7433/").unwrap();
        assert!(rendered.lines().count() >= 14);
    }
}
