//! Content-defined binary deltas. V1 is MAGIC, the base length (u32 LE),
//! then L + length + bytes, C + length + base offset, or E + EOF. All
//! operands are u32 LE. A copy can only read the supplied base, never bytes
//! already produced or a path chosen by the patch.
//!
//! This codec does not authenticate files. Callers must verify the patch and
//! the reconstructed setup against the feed and discard any partial output.
use crate::updates::MAX_SETUP_BYTES;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    sync::atomic::{AtomicBool, Ordering},
};

const MAGIC: &[u8; 16] = b"AVELIN-DELTA-V01";
const MIN: usize = 16 * 1024;
const AVG: usize = 64 * 1024;
const MAX: usize = 256 * 1024;
const IO: usize = 64 * 1024;
// Only the very last chunk can be shorter than MIN.
const MAX_OPS: u64 = MAX_SETUP_BYTES.div_ceil(MIN as u64);

// Deterministic Gear table, generated at compile time using SplitMix64.
// Gear chooses boundaries only. SHA-256 identifies a matching chunk.
const GEAR: [u64; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    let mut seed = 0u64;
    while i < table.len() {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[i] = z ^ (z >> 31);
        i += 1;
    }
    table
};

// Skip the guaranteed prefix, then increase the chance of cutting after AVG.
// The rolling state forgets old bytes, so boundaries can resynchronize after
// insertions. Short reads and input buffering must not affect the result.
fn chunks(input: impl Read, mut visit: impl FnMut(u32, &[u8]) -> Result<()>) -> Result<u32> {
    let mut input = BufReader::with_capacity(IO, input.take(MAX_SETUP_BYTES + 1));
    let mut chunk = Vec::with_capacity(MAX);
    let mut offset = 0u64;
    loop {
        chunk.clear();
        let mut gear = 0u64;
        while chunk.len() < MAX {
            let bytes = input.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            let bytes = &bytes[..bytes.len().min(MAX - chunk.len())];
            let skip = (MIN - 1).saturating_sub(chunk.len());
            let mut used = bytes.len();
            let mut cut = false;
            for (i, byte) in bytes.iter().enumerate().skip(skip) {
                gear = (gear << 1).wrapping_add(GEAR[*byte as usize]);
                let bits = if chunk.len() + i < AVG { 16 } else { 15 };
                if gear >> (64 - bits) == 0 {
                    used = i + 1;
                    cut = true;
                    break;
                }
            }
            chunk.extend_from_slice(&bytes[..used]);
            input.consume(used);
            if cut {
                break;
            }
        }
        if chunk.is_empty() {
            return Ok(offset as u32);
        }
        let end = offset + chunk.len() as u64;
        ensure!(end <= MAX_SETUP_BYTES, "delta input exceeds limit");
        visit(offset as u32, &chunk)?;
        offset = end;
    }
}

fn key(chunk: &[u8]) -> ([u8; 32], u32) {
    (Sha256::digest(chunk).into(), chunk.len() as u32)
}

fn emit_copy(patch: &mut impl Write, (offset, len): (u32, u32)) -> Result<()> {
    patch.write_all(b"C")?;
    patch.write_all(&len.to_le_bytes())?;
    patch.write_all(&offset.to_le_bytes())?;
    Ok(())
}

/// Index one digest and offset per unique base chunk, then stream the target.
/// Adjacent matching ranges become a single copy, avoiding small random reads.
pub fn create(base: impl Read, target: impl Read, patch: impl Write) -> Result<()> {
    let mut index = HashMap::new();
    let size = chunks(base, |offset, chunk| {
        index.entry(key(chunk)).or_insert(offset);
        Ok(())
    })?;
    let mut patch = BufWriter::with_capacity(IO, patch);
    patch.write_all(MAGIC)?;
    patch.write_all(&size.to_le_bytes())?;
    // Reserve the end marker now. Bound the patch even for unrelated inputs.
    let mut left = MAX_SETUP_BYTES - (MAGIC.len() as u64 + 4 + 1);
    let mut pending: Option<(u32, u32)> = None;
    chunks(target, |_, chunk| {
        let len = chunk.len() as u32;
        let source = index.get(&key(chunk)).copied();
        if let Some((offset, count)) = pending.as_mut()
            && source == Some(*offset + *count)
        {
            // Each contiguous range is contained in the bounded base.
            *count += len;
            return Ok(());
        }
        if let Some(range) = pending.take() {
            emit_copy(&mut patch, range)?;
        }
        let cost = if source.is_some() {
            9
        } else {
            5 + u64::from(len)
        };
        ensure!(cost <= left, "delta patch exceeds limit");
        left -= cost;
        if let Some(offset) = source {
            pending = Some((offset, len));
        } else {
            patch.write_all(b"L")?;
            patch.write_all(&len.to_le_bytes())?;
            patch.write_all(chunk)?;
        }
        Ok(())
    })?;
    if let Some(range) = pending {
        emit_copy(&mut patch, range)?;
    }
    patch.write_all(b"E")?;
    patch.flush()?;
    Ok(())
}

fn read_number(reader: &mut impl Read) -> Result<u64> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from(u32::from_le_bytes(bytes)))
}

fn active(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "delta cancelled");
    Ok(())
}

/// Reconstruct a complete setup into a private destination. No allocation or
/// seek beyond the actual base is derived from an untrusted instruction.
pub fn apply(
    mut base: impl Read + Seek,
    patch: impl Read,
    mut output: impl Write,
    expected_size: u64,
    cancel: &AtomicBool,
) -> Result<()> {
    active(cancel)?;
    ensure!(
        expected_size <= MAX_SETUP_BYTES,
        "delta output exceeds limit"
    );
    let mut patch = BufReader::with_capacity(IO, patch.take(MAX_SETUP_BYTES + 1));
    let mut magic = [0; MAGIC.len()];
    patch.read_exact(&mut magic)?;
    ensure!(&magic == MAGIC, "unknown delta format");
    let size = read_number(&mut patch)?;
    ensure!(
        size <= MAX_SETUP_BYTES && base.seek(SeekFrom::End(0))? == size,
        "delta base size mismatch"
    );
    let mut buffer = vec![0; IO];
    let mut left = expected_size;
    let mut ops_left = MAX_OPS;
    loop {
        active(cancel)?;
        let mut tag = [0];
        patch.read_exact(&mut tag)?;
        if tag[0] == b'E' {
            ensure!(left == 0, "incomplete delta output");
            ensure!(
                patch.fill_buf()?.is_empty() && patch.get_ref().limit() != 0,
                "oversized delta or trailing bytes"
            );
            output.flush()?;
            return active(cancel);
        }
        ensure!(ops_left > 0, "too many delta instructions");
        ops_left -= 1;
        let mut len = read_number(&mut patch)?;
        ensure!(len > 0 && len <= left, "invalid delta length");
        left -= len;
        let source: &mut dyn Read = match tag[0] {
            b'L' => &mut patch,
            b'C' => {
                let offset = read_number(&mut patch)?;
                // Both operands were widened from u32 before adding.
                ensure!(offset + len <= size, "delta copy outside base");
                ensure!(
                    base.seek(SeekFrom::Start(offset))? == offset,
                    "bad delta seek"
                );
                &mut base
            }
            _ => anyhow::bail!("unknown delta instruction"),
        };
        while len != 0 {
            active(cancel)?;
            let count = len.min(IO as u64) as usize;
            source.read_exact(&mut buffer[..count])?;
            active(cancel)?;
            output.write_all(&buffer[..count])?;
            len -= count as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn random_bytes(size: usize, mut x: u64) -> Vec<u8> {
        (0..size)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 56) as u8
            })
            .collect()
    }

    fn roundtrip(base: &[u8], target: &[u8]) -> Result<Vec<u8>> {
        let mut patch = Vec::new();
        create(base, target, &mut patch)?;
        let mut result = Vec::new();
        apply(
            Cursor::new(base),
            patch.as_slice(),
            &mut result,
            target.len() as u64,
            &AtomicBool::new(false),
        )?;
        assert_eq!(result, target);
        Ok(patch)
    }

    #[test]
    fn shifted_chunks_resynchronize_and_contiguous_copies_coalesce() -> Result<()> {
        let base = random_bytes(4 * 1024 * 1024, 91);
        let identical = roundtrip(&base, &base)?;
        assert_eq!(identical.len(), MAGIC.len() + 4 + 9 + 1);
        let mut changed = base.clone();
        changed.splice(74_911..74_911, b"a short insertion".iter().copied());
        changed.drain(2_500_000..2_501_000);
        changed.extend_from_slice(b"updated manifest and trailer");
        let patch = roundtrip(&base, &changed)?;
        assert!(patch.len() < base.len() / 3, "patch size {}", patch.len());
        Ok(())
    }

    #[test]
    fn arbitrary_and_repetitive_inputs_at_chunk_boundaries() -> Result<()> {
        for n in [0, 1, MIN - 1, MIN, MIN + 1, AVG, MAX - 1, MAX, MAX + 1] {
            let input = random_bytes(n, 876);
            roundtrip(&[], &input)?;
            roundtrip(&input, &[])?;
            roundtrip(&input, &random_bytes(n, 92))?;
        }
        let zeros = vec![0u8; MAX * 2];
        roundtrip(&zeros, &zeros)?;
        Ok(())
    }

    struct ShortReads<'a>(&'a [u8]);
    impl Read for ShortReads<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let len = buf.len().min(101);
            self.0.read(&mut buf[..len])
        }
    }

    #[test]
    fn boundaries_are_independent_of_read_sizes() -> Result<()> {
        let base = random_bytes(2 * MAX, 45);
        let target = &base[3..];
        let reference = roundtrip(&base, target)?;
        let mut patch = Vec::new();
        create(ShortReads(&base), ShortReads(target), &mut patch)?;
        assert_eq!(patch, reference);
        let mut result = Vec::new();
        apply(
            Cursor::new(base.as_slice()),
            ShortReads(&patch),
            &mut result,
            target.len() as u64,
            &AtomicBool::new(false),
        )?;
        assert_eq!(result, target);
        Ok(())
    }

    fn rejected(base: &[u8], patch: &[u8], expected: u64) {
        let mut output = Vec::new();
        assert!(
            apply(
                Cursor::new(base),
                patch,
                &mut output,
                expected,
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(output.len() as u64 <= expected);
    }

    #[test]
    fn reject_bad_header_lengths_offsets_instructions_and_trailing_data() -> Result<()> {
        let base = b"abc";
        let copy = roundtrip(base, base)?;
        let literal = roundtrip(base, b"xyz")?;
        let tag = MAGIC.len() + 4;
        for patch in [&copy, &literal] {
            for end in 0..patch.len() {
                rejected(base, &patch[..end], 3);
            }
            let mut changed = patch.clone();
            changed[0] ^= 1;
            rejected(base, &changed, 3);
            let mut changed = patch.clone();
            changed[tag] = b'?';
            rejected(base, &changed, 3);
            for bad in [0, u32::MAX] {
                let mut changed = patch.clone();
                changed[tag + 1..tag + 5].copy_from_slice(&bad.to_le_bytes());
                rejected(base, &changed, 3);
            }
            rejected(base, patch, 2);
            rejected(base, patch, 4);
            rejected(base, patch, MAX_SETUP_BYTES + 1);
            rejected(b"ab", patch, 3);
            rejected(base, &[patch.as_slice(), b"E"].concat(), 3);
        }
        for bad in [1, u32::MAX] {
            let mut changed = copy.clone();
            changed[tag + 5..tag + 9].copy_from_slice(&bad.to_le_bytes());
            rejected(base, &changed, 3);
        }
        Ok(())
    }

    #[test]
    fn tiny_copy_instructions_have_a_hard_count_limit() -> Result<()> {
        let mut patch = roundtrip(b"a", b"")?;
        patch.pop();
        for _ in 0..=MAX_OPS {
            emit_copy(&mut patch, (0, 1))?;
        }
        patch.push(b'E');
        rejected(b"a", &patch, MAX_OPS + 1);
        Ok(())
    }

    #[test]
    fn last_byte_of_a_two_gibibyte_base_is_addressable() -> Result<()> {
        // Simulate an exact-limit sparse base without allocating or hashing it.
        struct Sparse(u64);
        impl Seek for Sparse {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.0 = match pos {
                    SeekFrom::End(0) => MAX_SETUP_BYTES,
                    SeekFrom::Start(n) if n < MAX_SETUP_BYTES => n,
                    _ => panic!("unexpected seek {pos:?}"),
                };
                Ok(self.0)
            }
        }
        impl Read for Sparse {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert_eq!(self.0, MAX_SETUP_BYTES - 1);
                assert_eq!(buf.len(), 1);
                self.0 += 1;
                buf[0] = 42;
                Ok(1)
            }
        }
        let mut patch = MAGIC.to_vec();
        patch.extend_from_slice(&(MAX_SETUP_BYTES as u32).to_le_bytes());
        emit_copy(&mut patch, (MAX_SETUP_BYTES as u32 - 1, 1))?;
        patch.push(b'E');
        let mut output = Vec::new();
        apply(
            Sparse(0),
            patch.as_slice(),
            &mut output,
            1,
            &AtomicBool::new(false),
        )?;
        assert_eq!(output, [42]);
        patch[MAGIC.len()..MAGIC.len() + 4]
            .copy_from_slice(&(MAX_SETUP_BYTES as u32 + 1).to_le_bytes());
        rejected(&[], &patch, 1);
        Ok(())
    }

    #[test]
    fn cancellation_during_a_large_copy_limits_writes() -> Result<()> {
        struct CancelOnWrite(AtomicBool);
        impl Write for &CancelOnWrite {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                assert!(!self.0.swap(true, Ordering::Release));
                assert!(bytes.len() <= IO);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let base = random_bytes(MAX, 11);
        let patch = roundtrip(&base, &base)?;
        let target = CancelOnWrite(AtomicBool::new(false));
        for _ in 0..2 {
            let error = apply(
                Cursor::new(base.as_slice()),
                patch.as_slice(),
                &target,
                MAX as u64,
                &target.0,
            )
            .unwrap_err();
            assert!(error.to_string().contains("cancelled"));
        }
        Ok(())
    }
}
