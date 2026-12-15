//! The first file of a ZIP archive read as a stream ([`first_entry`]), as GLEIF publishes its
//! files (one CSV file in each `.zip`): its local header is read, then its data, stored or
//! deflated, until the deflate stream ends. The caller caps what it reads; the sizes a header
//! states are not trusted for that (a file written as a stream carries zeros there, a ZIP64 one
//! `0xFFFFFFFF`). The file is complete only when its CRC-32 and size match what the archive
//! states for it (the local header with its ZIP64 field, or the data descriptor after the data):
//! a cut-off or damaged file fails with `archive` at its end, never reads as a shorter one. A
//! malformed archive is an error, never a panic, and no central directory is needed, so a
//! download is read while it arrives.
use super::failure::Failure;
use anyhow::{bail, Result};
use std::io::{self, BufRead, BufReader, Read};

/// The signature of a local file header.
const LOCAL_HEADER: u32 = 0x0403_4b50;
/// The longest file name read (bytes); a longer one is no file of ours.
const NAME_CAP: usize = 1024;
/// The signature a data descriptor may start with.
const DESCRIPTOR: u32 = 0x0807_4b50;
/// The ID of the ZIP64 extended information extra field.
const ZIP64_FIELD: u16 = 0x0001;

/// The first file's name and its data as a reader, decompressed; at most `cap` bytes of it are
/// read (more fails with `size`). `at` names the archive in a failure. Only the methods every
/// ZIP writer uses: deflate (8), and stored (0) with its size in the header; an encrypted file is
/// refused.
pub fn first_entry<R: Read + Send + 'static>(
    mut inner: R,
    cap: u64,
    at: &str,
) -> Result<(String, Box<dyn Read + Send>)> {
    let broken = || Failure::new("archive").at(at.to_owned());
    let mut header = [0u8; 30];
    inner.read_exact(&mut header).map_err(|_| broken())?;
    let u16_at = |i: usize| u16::from_le_bytes([header[i], header[i + 1]]);
    let signature = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if signature != LOCAL_HEADER {
        bail!(broken());
    }
    let flags = u16_at(6);
    let method = u16_at(8);
    let u32_at =
        |i: usize| u32::from_le_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
    let crc = u32_at(14);
    let stored_size = u32_at(18);
    let header_size = u32_at(22);
    let name_len = usize::from(u16_at(26));
    let extra_len = u64::from(u16_at(28));
    // Bit 0: encrypted.
    if flags & 1 != 0 || name_len > NAME_CAP {
        bail!(broken());
    }
    let mut name = vec![0u8; name_len];
    inner.read_exact(&mut name).map_err(|_| broken())?;
    let name = String::from_utf8_lossy(&name).into_owned();
    let mut extra = vec![];
    let read = io::copy(&mut (&mut inner).take(extra_len), &mut extra).map_err(|_| broken())?;
    if read != extra_len {
        bail!(broken());
    }
    let zip64 = zip64_field(&extra);
    // Bit 3: the CRC-32 and sizes follow the data (a data descriptor), the header holds zeros.
    let expected = if flags & 8 == 0 {
        let size = match (header_size, &zip64) {
            (u32::MAX, Some(field)) => match field.get(..8) {
                Some(b) => u64::from_le_bytes(b.try_into().expect("8 bytes")),
                None => bail!(broken()),
            },
            (u32::MAX, None) => bail!(broken()),
            (size, _) => u64::from(size),
        };
        Some((crc, size))
    } else {
        None
    };
    let data = match method {
        // Stored data ends where its header says: only with the size written there (not after
        // the data, bit 3, nor in a ZIP64 field).
        0 if flags & 8 == 0 && stored_size != u32::MAX => {
            Data::Stored(inner.take(u64::from(stored_size)))
        }
        // The deflate stream ends by itself; what follows it (a data descriptor, the next
        // header) is read only for the descriptor.
        8 => Data::Deflated(flate2::bufread::DeflateDecoder::new(BufReader::new(inner))),
        _ => bail!(broken()),
    };
    Ok((
        name,
        Box::new(Capped {
            inner: Box::new(Checked {
                data,
                expected,
                zip64: zip64.is_some(),
                crc: flate2::Crc::new(),
                read: 0,
                done: false,
                broken: false,
            }),
            left: cap,
            at: at.to_owned(),
        }),
    ))
}

/// The data of the ZIP64 extended information field among a header's `extra` fields.
fn zip64_field(extra: &[u8]) -> Option<Vec<u8>> {
    let mut rest = extra;
    while rest.len() >= 4 {
        let id = u16::from_le_bytes([rest[0], rest[1]]);
        let len = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
        let field = rest.get(4..4 + len)?;
        if id == ZIP64_FIELD {
            return Some(field.to_vec());
        }
        rest = &rest[4 + len..];
    }
    None
}

/// A file's data as it is read from the archive.
enum Data<R: Read> {
    Stored(io::Take<R>),
    Deflated(flate2::bufread::DeflateDecoder<BufReader<R>>),
}

/// A file's data that checks, at its end, the CRC-32 and size it read against the header's
/// (`expected`) or, without them, the data descriptor that follows a deflate stream (8-byte ZIP64
/// sizes when the header carries a ZIP64 field or more than 4 GiB were read, as Java and Go write
/// them without one). A mismatch, and an archive that ends before the data or the descriptor
/// does, is a broken archive, and every later read fails too.
struct Checked<R: Read> {
    data: Data<R>,
    expected: Option<(u32, u64)>,
    zip64: bool,
    crc: flate2::Crc,
    read: u64,
    done: bool,
    broken: bool,
}
impl<R: Read> Checked<R> {
    /// The CRC-32 and size the archive states after the data.
    fn descriptor(&mut self) -> io::Result<(u32, u64)> {
        let Data::Deflated(decoder) = &mut self.data else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let inner = decoder.get_mut();
        let mut word = [0u8; 4];
        inner.read_exact(&mut word)?;
        // The signature is optional: without it, the first word is the CRC-32.
        if u32::from_le_bytes(word) == DESCRIPTOR {
            inner.read_exact(&mut word)?;
        }
        let crc = u32::from_le_bytes(word);
        let size = if self.zip64 || self.read > u64::from(u32::MAX) {
            let mut sizes = [0u8; 16];
            inner.read_exact(&mut sizes)?;
            u64::from_le_bytes(sizes[8..].try_into().expect("8 bytes"))
        } else {
            let mut sizes = [0u8; 8];
            inner.read_exact(&mut sizes)?;
            u64::from(u32::from_le_bytes(sizes[4..].try_into().expect("4 bytes")))
        };
        Ok((crc, size))
    }
}
impl<R: Read> Read for Checked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.broken {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let n = match &mut self.data {
            Data::Stored(data) => data.read(buf)?,
            Data::Deflated(data) => data.read(buf)?,
        };
        if n > 0 {
            self.crc.update(&buf[..n]);
            self.read += n as u64;
            return Ok(n);
        }
        let stated = match self.expected {
            Some(stated) => stated,
            None => self.descriptor().map_err(|e| {
                self.broken = true;
                // A download's own failure keeps its class; an archive that ends is broken.
                if e.get_ref().is_some_and(|r| r.is::<Failure>()) {
                    e
                } else {
                    io::ErrorKind::InvalidData.into()
                }
            })?,
        };
        if stated != (self.crc.sum(), self.read) {
            self.broken = true;
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.done = true;
        Ok(0)
    }
}

/// A reader that fails (`size`) past `left` bytes, and turns a broken stream into `archive`.
struct Capped {
    inner: Box<dyn Read + Send>,
    left: u64,
    at: String,
}
impl Read for Capped {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = match self.inner.read(buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(e) => {
                // A download's own failure stays what it is; a stream that does not inflate is
                // a broken archive.
                if e.get_ref().is_some_and(|r| r.is::<Failure>()) {
                    return Err(e);
                }
                return Err(io::Error::other(
                    Failure::new("archive").at(self.at.clone()),
                ));
            }
        };
        if n as u64 > self.left {
            return Err(io::Error::other(Failure::new("size").at(self.at.clone())));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// A buffered reader of [`first_entry`]'s data.
pub fn buffered(data: Box<dyn Read + Send>) -> impl BufRead + Send {
    BufReader::with_capacity(1 << 16, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A ZIP archive of one file: deflated as `zip -` writes a stream (no sizes in the header, a
    /// data descriptor after the data), or stored with its CRC-32 and sizes.
    pub fn zipped(name: &str, data: &[u8], deflate: bool) -> Vec<u8> {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let mut out = vec![];
        out.extend(LOCAL_HEADER.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        // Deflated: written as a stream (a data descriptor follows, no sizes); stored: its sizes.
        out.extend((if deflate { 8u16 } else { 0 }).to_le_bytes());
        out.extend((if deflate { 8u16 } else { 0 }).to_le_bytes());
        out.extend([0u8; 4]); // time, date
        out.extend((if deflate { 0 } else { crc.sum() }).to_le_bytes());
        let size = if deflate { 0 } else { data.len() as u32 };
        out.extend(size.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(4u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend([0xFFu8; 4]); // an extra field
        if deflate {
            let mut e = flate2::write::DeflateEncoder::new(vec![], flate2::Compression::fast());
            e.write_all(data).unwrap();
            let compressed = e.finish().unwrap();
            out.extend(&compressed);
            out.extend(0x0807_4b50u32.to_le_bytes()); // the data descriptor's signature
            out.extend(crc.sum().to_le_bytes());
            out.extend((compressed.len() as u32).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
        } else {
            out.extend(data);
        }
        out.extend(b"PK\x01\x02 central directory follows");
        out
    }

    /// A ZIP64 archive of one deflated file as GLEIF writes its golden copies (seen 2026-12-15:
    /// flags 2, the CRC-32 in the local header, both sizes `0xFFFFFFFF` there and in a ZIP64
    /// field, no data descriptor, the central directory right after the data).
    pub fn zipped64(name: &str, data: &[u8]) -> Vec<u8> {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let mut e = flate2::write::DeflateEncoder::new(vec![], flate2::Compression::fast());
        e.write_all(data).unwrap();
        let compressed = e.finish().unwrap();
        let mut out = vec![];
        out.extend(LOCAL_HEADER.to_le_bytes());
        out.extend(45u16.to_le_bytes());
        out.extend(2u16.to_le_bytes());
        out.extend(8u16.to_le_bytes());
        out.extend([0u8; 4]); // time, date
        out.extend(crc.sum().to_le_bytes());
        out.extend([0xFFu8; 8]);
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(1u16.to_le_bytes()); // the ZIP64 field
        out.extend(16u16.to_le_bytes());
        out.extend((data.len() as u64).to_le_bytes());
        out.extend((compressed.len() as u64).to_le_bytes());
        out.extend(&compressed);
        out.extend(b"PK\x01\x02 central directory follows");
        out
    }

    fn read(archive: Vec<u8>, cap: u64) -> Result<(String, Vec<u8>)> {
        let (name, mut data) = first_entry(io::Cursor::new(archive), cap, "test")?;
        let mut out = vec![];
        data.read_to_end(&mut out)?;
        Ok((name, out))
    }

    #[test]
    fn the_first_file_reads_stored_or_deflated() {
        let text =
            b"LEI,Entity.LegalName\n5493001KJTIIGC8Y1R12,Bloomberg Finance L.P.\n".repeat(50);
        for deflate in [true, false] {
            let (name, data) = read(zipped("x.csv", &text, deflate), 1 << 20).unwrap();
            assert_eq!(name, "x.csv");
            assert_eq!(data, text);
        }
        let (name, data) = read(zipped64("x.csv", &text), 1 << 20).unwrap();
        assert_eq!(name, "x.csv");
        assert_eq!(data, text);
    }

    /// The failure class of a read's error.
    fn class(e: &anyhow::Error) -> Option<&'static str> {
        e.chain()
            .find_map(|c| {
                c.downcast_ref::<Failure>().or_else(|| {
                    c.downcast_ref::<io::Error>()
                        .and_then(|e| e.get_ref())
                        .and_then(|r| r.downcast_ref::<Failure>())
                })
            })
            .map(|f| f.class)
    }

    /// A file cut off anywhere (in its data, at the end of the deflate stream, in its data
    /// descriptor), or whose CRC-32 or size is not the one the archive states, fails with
    /// `archive` instead of reading as a shorter file.
    #[test]
    fn a_cut_off_or_damaged_file_never_reads_as_complete() {
        // Varied bytes, so the deflate stream is long enough to cut inside it.
        let text: Vec<u8> = (0..20_000u32)
            .flat_map(|n| format!("{n},{}\n", n.wrapping_mul(2_654_435_761)).into_bytes())
            .collect();
        let tail = b"PK\x01\x02 central directory follows".len();
        let header = |archive: &[u8]| {
            30 + usize::from(u16::from_le_bytes([archive[26], archive[27]]))
                + usize::from(u16::from_le_bytes([archive[28], archive[29]]))
        };
        let mut bad = vec![];
        for archive in [
            zipped("x.csv", &text, true),
            zipped("x.csv", &text, false),
            zipped64("x.csv", &text),
        ] {
            let data_end = archive.len() - tail;
            let start = header(&archive);
            // In the data, and right where the data (or its descriptor) ends.
            for cut in [start + (data_end - start) / 3, data_end - 20, data_end - 1] {
                bad.push(archive[..cut].to_vec());
            }
        }
        // A deflated file cut at the end of its stream, before its descriptor.
        let streamed = zipped("x.csv", &text, true);
        bad.push(streamed[..streamed.len() - tail - 16].to_vec());
        // Another CRC-32 (in the header, in the descriptor) or another size than read.
        let mut crc = zipped("x.csv", &text, false);
        crc[14] ^= 1;
        let mut descriptor_crc = streamed.clone();
        let at = streamed.len() - tail - 12;
        descriptor_crc[at] ^= 1;
        let mut descriptor_size = streamed.clone();
        descriptor_size[streamed.len() - tail - 4] ^= 1;
        let mut size64 = zipped64("x.csv", &text);
        size64[30 + 5 + 4] ^= 1;
        let mut crc64 = zipped64("x.csv", &text);
        crc64[14] ^= 1;
        bad.extend([crc, descriptor_crc, descriptor_size, size64, crc64]);
        for (n, archive) in bad.into_iter().enumerate() {
            let failed = read(archive, 1 << 24).unwrap_err();
            assert_eq!(class(&failed), Some("archive"), "{n}: {failed:#}");
        }
        // A failed check stays failed: the next read does not parse what follows.
        let mut damaged = zipped("x.csv", &text, true);
        let at = damaged.len() - tail - 12;
        damaged[at] ^= 1;
        let (_, mut data) = first_entry(io::Cursor::new(damaged), 1 << 24, "test").unwrap();
        let mut out = vec![];
        assert!(data.read_to_end(&mut out).is_err());
        assert!(data.read(&mut [0u8; 16]).is_err());
    }

    /// A download that fails while the data descriptor is read keeps the download's class.
    #[test]
    fn a_download_failure_in_the_descriptor_keeps_its_class() {
        struct Failing(io::Cursor<Vec<u8>>);
        impl Read for Failing {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.read(buf)? {
                    0 => Err(io::Error::other(Failure::new("download"))),
                    n => Ok(n),
                }
            }
        }
        let text = b"a,b\n1,2\n".repeat(100);
        let archive = zipped("x.csv", &text, true);
        let tail = b"PK\x01\x02 central directory follows".len();
        // Cut inside the descriptor: its read hits the download's failure.
        let cut = archive[..archive.len() - tail - 6].to_vec();
        let (_, mut data) = first_entry(Failing(io::Cursor::new(cut)), 1 << 20, "test").unwrap();
        let mut out = vec![];
        let failed = anyhow::Error::from(data.read_to_end(&mut out).unwrap_err());
        assert_eq!(class(&failed), Some("download"), "{failed:#}");
    }

    #[test]
    fn a_cap_or_a_broken_archive_fails_without_a_panic() {
        let text = vec![b'x'; 10_000];
        let failed = read(zipped("x.csv", &text, true), 1000).unwrap_err();
        assert_eq!(class(&failed), Some("size"));
        // Not a ZIP, cut short, encrypted, another method, a deflate stream that breaks.
        let mut encrypted = zipped("x.csv", b"abc", true);
        encrypted[6] |= 1;
        let mut bzip2 = zipped("x.csv", b"abc", true);
        bzip2[8] = 12;
        // Stored, its size after the data only.
        let mut streamed = zipped("x.csv", b"abc", false);
        streamed[6] = 8;
        let mut garbled = zipped("x.csv", &text, true);
        let n = garbled.len();
        garbled[40..n - 50].iter_mut().for_each(|b| *b = 0xFF);
        for bad in [
            b"not a zip archive at all, but long enough".to_vec(),
            zipped("x.csv", b"abc", true)[..20].to_vec(),
            encrypted,
            bzip2,
            streamed,
            garbled,
        ] {
            let failed = read(bad, 1 << 20).unwrap_err();
            assert_eq!(class(&failed), Some("archive"), "{failed:#}");
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut gen = super::super::testgen::Gen::new("zip_random_bytes", 0x5a17);
        for _ in 0..2000 {
            let mut bytes = zipped("x.csv", b"a,b\n1,2\n", gen.chance(2));
            for _ in 0..1 + gen.below(8) {
                let i = gen.below(bytes.len());
                bytes[i] = gen.next() as u8;
            }
            bytes.truncate(gen.below(bytes.len() + 1));
            let _ = read(bytes, 1 << 16);
        }
    }
}
