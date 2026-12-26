//! The footer a recovery image ends in for the bootloader to verify it by:
//! an unsigned vbmeta image holding the image's digest, laid out over the
//! whole partition as avbtool's `add_hash_footer --algorithm NONE` lays it.
//! An unlocked bootloader boots such an image whatever its digest; it gives
//! up on the whole slot when the footer at the partition's end points at
//! anything but a vbmeta image, as a stock footer left behind an image
//! written over the start of the partition does.

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

/// The unit avbtool lays an image and its vbmeta image out in.
const BLOCK: usize = 4096;
const FOOTER_LEN: usize = 64;
const HEADER_LEN: usize = 256;
const TAG_HASH: u64 = 2;
const RELEASE: &[u8] = b"skyward-pack";

/// `image` grown to fill a `partition_size`-byte partition named
/// `partition`: the image, its vbmeta image from the next block on, and the
/// footer locating that in the partition's last bytes, zeros between. The
/// vbmeta image carries `rollback_index`, which the bootloader holds against
/// its stored one per partition: a stock recovery written there first set
/// the bar, and a lower image is refused as a rollback even unlocked.
pub fn footed(image: &[u8], partition: &str, partition_size: usize, salt: &[u8], rollback_index: u64) -> Result<Vec<u8>> {
    ensure!(
        partition_size >= 2 * BLOCK && partition_size.is_multiple_of(BLOCK),
        "partition size {partition_size} for {partition} must be a multiple of {BLOCK} bytes (at least {})",
        2 * BLOCK
    );
    let digest = Sha256::new().chain_update(salt).chain_update(image).finalize();
    let vbmeta = vbmeta(&hash_descriptor(image.len() as u64, partition, salt, &digest), rollback_index);
    let offset = image.len().checked_next_multiple_of(BLOCK).context("image size overflow")?;
    let vbmeta_padded = vbmeta.len().checked_next_multiple_of(BLOCK).context("vbmeta size overflow")?;
    let end = offset.checked_add(vbmeta_padded).context("vbmeta offset overflow")?;
    let required = end.checked_add(BLOCK).context("partition size overflow")?;
    ensure!(
        required <= partition_size,
        "a {}-byte image and its vbmeta image do not fit a {partition_size}-byte {partition} partition beside its footer",
        image.len()
    );
    let mut out = Vec::with_capacity(partition_size);
    out.extend_from_slice(image);
    out.resize(offset, 0);
    out.extend_from_slice(&vbmeta);
    out.resize(partition_size - FOOTER_LEN, 0);
    out.extend_from_slice(b"AVBf");
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    for n in [image.len(), offset, vbmeta.len()] {
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.resize(partition_size, 0);
    Ok(out)
}

/// A descriptor saying the first `image_size` bytes of `partition`, salted
/// with `salt`, hash to `digest` under SHA-256.
fn hash_descriptor(image_size: u64, partition: &str, salt: &[u8], digest: &[u8]) -> Vec<u8> {
    let mut algorithm = [0u8; 32];
    algorithm[..6].copy_from_slice(b"sha256");
    let mut d = Vec::new();
    d.extend_from_slice(&TAG_HASH.to_be_bytes());
    // How many bytes follow these first sixteen, once they are known.
    d.extend_from_slice(&0u64.to_be_bytes());
    d.extend_from_slice(&image_size.to_be_bytes());
    d.extend_from_slice(&algorithm);
    // The lengths of the name, salt and digest, then the flags.
    for n in [partition.len(), salt.len(), digest.len(), 0] {
        d.extend_from_slice(&(n as u32).to_be_bytes());
    }
    d.extend_from_slice(&[0; 60]);
    d.extend_from_slice(partition.as_bytes());
    d.extend_from_slice(salt);
    d.extend_from_slice(digest);
    d.resize(d.len().next_multiple_of(8), 0);
    let following = (d.len() - 16) as u64;
    d[8..16].copy_from_slice(&following.to_be_bytes());
    d
}

/// An unsigned vbmeta image holding `descriptors`: its header, an empty
/// authentication block and the descriptors as its auxiliary block.
fn vbmeta(descriptors: &[u8], rollback_index: u64) -> Vec<u8> {
    let aux = descriptors.len().next_multiple_of(64);
    let mut v = Vec::with_capacity(HEADER_LEN + aux);
    v.extend_from_slice(b"AVB0");
    // The libavb version it needs, 1.0.
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u64.to_be_bytes());
    v.extend_from_slice(&(aux as u64).to_be_bytes());
    // No signing algorithm.
    v.extend_from_slice(&0u32.to_be_bytes());
    // The offsets and sizes of the hash, the signature, the public key, its
    // metadata and the descriptors, then the rollback index, which ends the
    // eleven 8-byte fields of the header at the flags.
    let n = descriptors.len();
    let fields: [u64; 11] = [0, 0, 0, 0, n as u64, 0, n as u64, 0, 0, n as u64, rollback_index];
    for field in fields {
        v.extend_from_slice(&field.to_be_bytes());
    }
    // The flags, and the four zero bytes before the release string.
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(RELEASE);
    v.resize(HEADER_LEN, 0);
    v.extend_from_slice(descriptors);
    v.resize(HEADER_LEN + aux, 0);
    v
}

/// The rollback index of the unsigned vbmeta image at `vbmeta_offset` in a
/// stock recovery image, which the built recovery carries on: the
/// bootloader refuses an image whose index is below the one stored on the
/// phone, whatever the lock state.
pub fn stock_rollback_index(stock: &[u8]) -> Option<u64> {
    let footer = stock.len().checked_sub(FOOTER_LEN)?;
    if stock.get(footer..footer + 4)? != b"AVBf" {
        return None;
    }
    let f_maj = u32::from_be_bytes(stock.get(footer + 4..footer + 8)?.try_into().ok()?);
    let f_min = u32::from_be_bytes(stock.get(footer + 8..footer + 12)?.try_into().ok()?);
    if (f_maj, f_min) != (1, 0) {
        return None;
    }
    let offset = usize::try_from(u64::from_be_bytes(stock.get(footer + 20..footer + 28)?.try_into().ok()?)).ok()?;
    let end = offset.checked_add(HEADER_LEN)?;
    let header = stock.get(offset..end)?;
    if header.get(..4)? != b"AVB0" {
        return None;
    }
    let v_maj = u32::from_be_bytes(header.get(4..8)?.try_into().ok()?);
    if v_maj != 1 {
        return None;
    }
    Some(u64::from_be_bytes(header[112..120].try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: [u8; 32] = [0x5a; 32];

    /// What avbtool 1.4.0 makes of `len` bytes of `S`, given by
    /// `add_hash_footer --partition_size 81920 --partition_name recovery
    /// --algorithm NONE --salt 5a…5a --internal_release_string skyward-pack`.
    fn avbtool(len: usize) -> &'static [u8] {
        match len {
            4096 => include_bytes!("../tests/avb-footer-4096.bin"),
            1000 => include_bytes!("../tests/avb-footer-1000.bin"),
            _ => unreachable!(),
        }
    }

    #[test]
    fn the_footer_is_avbtools_byte_for_byte() {
        for len in [4096, 1000] {
            let got = footed(&vec![b'S'; len], "recovery", 81920, &SALT, 0).unwrap();
            assert!(got == avbtool(len), "a {len}-byte image");
        }
    }

    #[test]
    fn an_image_that_leaves_no_room_for_its_vbmeta_and_footer_is_refused() {
        let image = vec![b'S'; 8192];
        assert!(footed(&image, "recovery", 16384, &SALT, 0).is_ok(), "a block each for the vbmeta image and the footer");
        assert!(footed(&image, "recovery", 12288, &SALT, 0).is_err());
    }

    #[test]
    fn the_rollback_index_is_carried_from_the_stock_image() {
        for len in [4096, 1000] {
            let stock = avbtool(len);
            assert_eq!(stock_rollback_index(stock), Some(0), "an avbtool image");
        }
        let mut raised = avbtool(4096).to_vec();
        let footer = raised.len() - FOOTER_LEN;
        let offset = u64::from_be_bytes(raised[footer + 20..footer + 28].try_into().unwrap()) as usize;
        raised[offset + 112..offset + 120].copy_from_slice(&1u64.to_be_bytes());
        assert_eq!(stock_rollback_index(&raised), Some(1), "a stock image set at 1");
        assert_eq!(stock_rollback_index(&[0; 512]), None, "not an image with a footer");
    }

    #[test]
    fn footed_rejects_unaligned_or_tiny_partition_sizes() {
        let image = vec![b'S'; 4096];
        for bad in [0, 4096, 12287, 16385] {
            assert!(footed(&image, "recovery", bad, &SALT, 0).is_err(), "size {bad} must fail");
        }
    }

    #[test]
    fn stock_rollback_index_rejects_overflow_offsets_and_bad_versions() {
        let mut corrupt = vec![0u8; 4096];
        let footer = corrupt.len() - FOOTER_LEN;
        corrupt[footer..footer + 4].copy_from_slice(b"AVBf");
        corrupt[footer + 4..footer + 8].copy_from_slice(&1u32.to_be_bytes());
        corrupt[footer + 8..footer + 12].copy_from_slice(&0u32.to_be_bytes());
        corrupt[footer + 20..footer + 28].copy_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(stock_rollback_index(&corrupt), None, "u64::MAX offset does not overflow");

        corrupt[footer + 20..footer + 28].copy_from_slice(&(u64::MAX - 10).to_be_bytes());
        assert_eq!(stock_rollback_index(&corrupt), None, "near-MAX offset does not overflow");

        let mut bad_ver = avbtool(4096).to_vec();
        let f = bad_ver.len() - FOOTER_LEN;
        bad_ver[f + 4..f + 8].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(stock_rollback_index(&bad_ver), None, "unknown AVBf major version rejected");
    }
}
