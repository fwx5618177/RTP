//! RTM4 snapshots omit an identical right channel without changing PCM.
//! The lane count's high bit is reserved for these records.
const FULL: usize = 8 + 2 * super::super::STEREO;
pub(super) const SHORT: usize = 8 + super::super::STEREO;
pub(super) const FLAG: u8 = 0x80;
const _: () = assert!(super::MAX < FLAG as usize);

// Run before any control messages are appended. Keep the input intact
// until every lane has been checked, including the last sample.
pub(super) fn pack(record: &mut Vec<u8>) {
    let count = usize::from(record[0]);
    debug_assert_eq!(record.len(), 1 + count * FULL);
    // Combine bit differences so the compiler can compare many pairs at a
    // time. Check the first pair separately for ordinary stereo material.
    for row in record[1..].chunks_exact(FULL) {
        let pcm = &row[8..];
        if pcm[..2] != pcm[2..4]
            || pcm
                .chunks_exact(4)
                .fold(0u8, |diff, p| diff | (p[0] ^ p[2]) | (p[1] ^ p[3]))
                != 0
        {
            return;
        }
    }
    record[0] |= FLAG;
    for i in 0..count {
        let src = 1 + i * FULL;
        let dst = 1 + i * SHORT;
        record.copy_within(src..src + 8, dst);
        // A single lane of scratch keeps the read and write slices
        // non-overlapping, even for the first member of the group.
        let mut mono = [0u8; SHORT - 8];
        for (out, pair) in mono
            .chunks_exact_mut(2)
            .zip(record[src + 8..src + FULL].chunks_exact(4))
        {
            out.copy_from_slice(&pair[..2]);
        }
        record[dst + 8..dst + SHORT].copy_from_slice(&mono);
    }
    record.truncate(1 + count * SHORT);
}

// Snapshots are stored without the count byte. Expand from the end to
// preserve unread samples and membership IDs in the shared allocation.
pub(super) fn expand(rows: &mut Vec<u8>) {
    let count = rows.len() / SHORT;
    rows.resize(count * FULL, 0);
    for i in (0..count).rev() {
        let src = i * SHORT;
        let dst = i * FULL;
        let mut mono = [0u8; SHORT - 8];
        mono.copy_from_slice(&rows[src + 8..src + SHORT]);
        for (pair, sample) in rows[dst + 8..dst + FULL]
            .chunks_exact_mut(4)
            .zip(mono.chunks_exact(2))
        {
            pair.copy_from_slice(&[sample[0], sample[1], sample[0], sample[1]]);
        }
        rows.copy_within(src..src + 8, dst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(count: usize) -> Vec<u8> {
        let mut data = vec![count as u8];
        for id in 1..=count {
            data.extend_from_slice(&(id as u64).to_be_bytes());
            for n in 0..960 {
                let pcm = ((n * 301 + id) as i16).to_le_bytes();
                data.extend_from_slice(&pcm);
                data.extend_from_slice(&pcm);
            }
        }
        data
    }

    #[test]
    fn lossless_and_ordered_at_every_room_size() {
        for count in [1, 2, 3, super::super::MAX] {
            let original = snapshot(count);
            let mut record = original.clone();
            pack(&mut record);
            assert_eq!(record[0], FLAG | count as u8);
            assert_eq!(record.len(), 1 + count * SHORT);
            let mut rows = record.split_off(1);
            expand(&mut rows);
            assert_eq!(rows.len(), count * FULL);
            assert_eq!(rows, original[1..]);
        }
    }

    #[test]
    fn even_a_single_different_sample_keeps_all_rows_stereo() {
        for byte in [9, FULL + 55, 3 * FULL] {
            let mut original = snapshot(3);
            original[byte] ^= 1;
            let mut record = original.clone();
            pack(&mut record);
            assert_eq!(record, original);
        }
    }
}
