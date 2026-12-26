//! Reads the two kinds of compression that only Kafka needs: Snappy and LZ4.

use anyhow::{ensure, Context, Result};

/// More than this is not a batch of messages.
const LARGEST: usize = 256 << 20;
const SHORT: &str = "compressed data is broken";

/// Copies from what is already there, which may reach into what is being written.
fn again(out: &mut Vec<u8>, back: usize, n: usize) -> Result<()> {
    ensure!(back > 0 && back <= out.len() && out.len() + n <= LARGEST, SHORT);
    let from = out.len() - back;
    if back >= n {
        out.extend_from_within(from..from + n);
    } else {
        for i in 0..n {
            out.push(out[from + i]);
        }
    }
    Ok(())
}

fn snappy_block(b: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let (mut len, mut at) = (0usize, 0);
    loop {
        let c = *b.get(at).context(SHORT)?;
        ensure!(at < 5, SHORT);
        len |= usize::from(c & 127) << (7 * at);
        at += 1;
        if c < 128 {
            break;
        }
    }
    ensure!(len <= LARGEST && out.len() + len <= LARGEST, SHORT);
    let begin = out.len();
    // What is said about the length may be a lie.
    out.reserve(len.min(b.len() * 32));
    let little = |at: usize, n: usize| -> Result<usize> {
        let s = b.get(at..at + n).context(SHORT)?;
        Ok(s.iter().rev().fold(0, |v, x| v << 8 | usize::from(*x)))
    };
    // A copy may only reach back to the beginning of this block.
    let copy = |out: &mut Vec<u8>, back: usize, n: usize| -> Result<()> {
        ensure!(back <= out.len() - begin, SHORT);
        again(out, back, n)
    };
    while at < b.len() {
        let t = usize::from(b[at]);
        at += 1;
        match t & 3 {
            0 => {
                let mut n = t >> 2;
                if n >= 60 {
                    let more = n - 59;
                    n = little(at, more)?;
                    at += more;
                }
                out.extend_from_slice(b.get(at..at + n + 1).context(SHORT)?);
                at += n + 1;
            }
            1 => {
                copy(out, (t >> 5) << 8 | little(at, 1)?, (t >> 2 & 7) + 4)?;
                at += 1;
            }
            k => {
                let n = if k == 2 { 2 } else { 4 };
                copy(out, little(at, n)?, (t >> 2) + 1)?;
                at += n;
            }
        }
        ensure!(out.len() - begin <= len, SHORT);
    }
    ensure!(out.len() - begin == len, SHORT);
    Ok(())
}

/// One block, or the blocks that the Java library writes.
pub fn snappy(b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let Some(mut rest) = b.strip_prefix(b"\x82SNAPPY\0") else {
        snappy_block(b, &mut out)?;
        return Ok(out);
    };
    rest = rest.get(8..).context(SHORT)?;
    while !rest.is_empty() {
        let (n, r) = rest.split_first_chunk::<4>().context(SHORT)?;
        let n = u32::from_be_bytes(*n) as usize;
        snappy_block(r.get(..n).context(SHORT)?, &mut out)?;
        rest = &r[n..];
    }
    Ok(out)
}

fn lz4_block(b: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let mut at = 0;
    let more = |at: &mut usize, n: usize| -> Result<usize> {
        let mut n = n;
        if n == 15 {
            loop {
                let c = *b.get(*at).context(SHORT)?;
                *at += 1;
                n += usize::from(c);
                if c < 255 {
                    break;
                }
            }
        }
        Ok(n)
    };
    while at < b.len() {
        let t = usize::from(b[at]);
        at += 1;
        let n = more(&mut at, t >> 4)?;
        ensure!(out.len() + n <= LARGEST, SHORT);
        out.extend_from_slice(b.get(at..at + n).context(SHORT)?);
        at += n;
        // The last one has nothing to repeat.
        if at == b.len() {
            return Ok(());
        }
        let back = b.get(at..at + 2).context(SHORT)?;
        at += 2;
        let n = more(&mut at, t & 15)? + 4;
        again(out, usize::from(back[0]) | usize::from(back[1]) << 8, n)?;
    }
    Ok(())
}

/// Frames, as all current tools write them.
pub fn lz4(mut b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let (head, rest) = b.split_first_chunk::<6>().context(SHORT)?;
        ensure!(head[..4] == [4, 0x22, 0x4d, 0x18], "this is not an LZ4 frame");
        let flags = head[4];
        ensure!(flags >> 6 == 1 && flags & 1 == 0, "this kind of LZ4 frame is not supported");
        // The length of all, if it is there, and a checksum.
        let skip = if flags & 8 != 0 { 9 } else { 1 };
        b = rest.get(skip..).context(SHORT)?;
        let begin = out.len();
        loop {
            let (n, rest) = b.split_first_chunk::<4>().context(SHORT)?;
            let n = u32::from_le_bytes(*n);
            b = rest;
            if n == 0 {
                break;
            }
            let len = (n & 0x7fff_ffff) as usize;
            let block = b.get(..len).context(SHORT)?;
            if n >> 31 == 1 {
                ensure!(out.len() + len <= LARGEST, SHORT);
                out.extend_from_slice(block);
            } else {
                lz4_block(block, &mut out)?;
            }
            b = b.get(len + if flags & 16 != 0 { 4 } else { 0 }..).context(SHORT)?;
        }
        ensure!(out.len() >= begin, SHORT);
        if flags & 4 != 0 {
            b = b.get(4..).context(SHORT)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snappy_blocks() {
        // Wikipedia is a free, web-based encyclopedia: "Wikipedia " then a copy.
        let b = [&[20u8, 9 << 2][..], b"Wikipedia ", &[(10 - 1) << 2 | 2, 10, 0]].concat();
        assert_eq!(snappy(&b).unwrap(), b"Wikipedia Wikipedia ");
        // A copy that reaches into itself.
        assert_eq!(snappy(&[6, 0, b'a', (5 - 4) << 2 | 1, 1]).unwrap(), b"aaaaaa");
        let framed =
            [&b"\x82SNAPPY\0\0\0\0\x01\0\0\0\x01"[..], &[0, 0, 0, 3, 1, 0, b'x', 0, 0, 0, 3, 1, 0, b'y']]
                .concat();
        assert_eq!(snappy(&framed).unwrap(), b"xy");
        for bad in
            [&[][..], &[5], &[5, 0], &[1, 1, 9], &[3, 0, b'a', 2, 2, 0], &[255; 9], &[1, 0, b'a', 0, b'b']]
        {
            assert!(snappy(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn lz4_frames() {
        // Four letters, then sixteen more that repeat them, then a last one.
        let block = [0x4f, b'a', b'b', b'c', b'd', 4, 0, 0, 0x10, b'!'];
        let mut f = vec![4, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82, block.len() as u8, 0, 0, 0];
        f.extend(block);
        f.extend([2, 0, 0, 0x80, b'x', b'y', 0, 0, 0, 0]);
        assert_eq!(lz4(&f).unwrap(), b"abcdabcdabcdabcdabcdabc!xy");
        for n in 1..f.len() {
            assert!(lz4(&f[..n]).is_err(), "{n}");
        }
        f[8 + 4 + 5] = 9;
        assert!(lz4(&f).is_err());
    }
}
