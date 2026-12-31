use gix_hash::ObjectId;
use sha2::Digest as _;

/// SHA-1 collision attack detected while hashing.
#[derive(Debug)]
pub(super) struct CollisionError {
    /// Plain SHA-1 digest of the hashed data.
    pub(super) digest: ObjectId,
}

/// Error from [`hash_object_stream`].
#[derive(Debug)]
pub(super) enum HashStreamError {
    Read(std::io::Error),
    Collision(CollisionError),
}

/// Incremental hasher for any of the hash functions that Git supports.
enum Hasher {
    Sha1(sha1dc::Hasher),
    Sha256(sha2::Sha256),
}

impl Hasher {
    fn new(hash_kind: gix_hash::Kind) -> Self {
        match hash_kind {
            gix_hash::Kind::Sha1 => Self::Sha1(sha1dc::Hasher::new()),
            gix_hash::Kind::Sha256 => Self::Sha256(sha2::Sha256::new()),
            _ => unreachable!(), // non-exhaustive enum
        }
    }

    /// Creates a hasher for a Git object, already fed with the object header.
    fn new_object(hash_kind: gix_hash::Kind, obj_kind: gix_object::Kind, obj_size: u64) -> Self {
        let mut hasher = Self::new(hash_kind);
        hasher.update(&gix_object::encode::loose_header(obj_kind, obj_size));
        hasher
    }

    fn update(&mut self, data: &[u8]) {
        match *self {
            Self::Sha1(ref mut hasher) => hasher.update(data),
            Self::Sha256(ref mut hasher) => hasher.update(data),
        }
    }

    /// Returns the digest, or an error if a SHA-1 collision attack is detected.
    fn finalize(self) -> Result<ObjectId, CollisionError> {
        match self {
            Self::Sha1(hasher) => match hasher.finalize() {
                Ok(digest) => Ok(ObjectId::Sha1(digest.to_bytes())),
                Err(collision) => Err(CollisionError {
                    digest: ObjectId::Sha1(collision.digest().to_bytes()),
                }),
            },
            Self::Sha256(hasher) => Ok(ObjectId::Sha256(hasher.finalize().into())),
        }
    }
}

/// Calculates the ID of the Git object with the given kind and data.
pub(super) fn hash_object(
    hash_kind: gix_hash::Kind,
    obj_kind: gix_object::Kind,
    data: &[u8],
) -> Result<ObjectId, CollisionError> {
    let mut hasher = Hasher::new_object(hash_kind, obj_kind, data.len().try_into().unwrap());
    hasher.update(data);
    hasher.finalize()
}

/// Calculates the ID of a Git object whose data is read from a stream.
///
/// Reads exactly `obj_size` bytes, and fails with
/// [`std::io::ErrorKind::UnexpectedEof`] if the stream has fewer.
pub(super) fn hash_object_stream(
    hash_kind: gix_hash::Kind,
    obj_kind: gix_object::Kind,
    obj_size: u64,
    stream: &mut impl std::io::Read,
) -> Result<ObjectId, HashStreamError> {
    let mut hasher = Hasher::new_object(hash_kind, obj_kind, obj_size);

    let mut buf = vec![0; 64 * 1024];
    let mut remaining = obj_size;
    while remaining != 0 {
        let chunk_len = usize::try_from(remaining).map_or(buf.len(), |n| n.min(buf.len()));
        let chunk = &mut buf[..chunk_len];
        stream.read_exact(chunk).map_err(HashStreamError::Read)?;
        hasher.update(chunk);
        remaining -= u64::try_from(chunk_len).unwrap();
    }

    hasher.finalize().map_err(HashStreamError::Collision)
}

/// Writer that hashes everything written to the inner writer.
pub(super) struct HashWriter<T: std::io::Write> {
    hasher: Hasher,
    inner: T,
}

impl<T: std::io::Write> HashWriter<T> {
    pub(super) fn new(inner: T, hash_kind: gix_hash::Kind) -> Self {
        Self {
            hasher: Hasher::new(hash_kind),
            inner,
        }
    }

    /// Returns the inner writer and the digest of the written data.
    pub(super) fn finish(self) -> Result<(T, ObjectId), CollisionError> {
        let digest = self.hasher.finalize()?;
        Ok((self.inner, digest))
    }
}

impl<T: std::io::Write> std::io::Write for HashWriter<T> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use gix_hash::ObjectId;

    use super::{HashStreamError, HashWriter, Hasher, hash_object, hash_object_stream};

    const HASH_KINDS: [gix_hash::Kind; 2] = [gix_hash::Kind::Sha1, gix_hash::Kind::Sha256];

    // First 320 bytes of https://shattered.io/static/shattered-1.pdf, which end
    // with the second block of the collision attack.
    const SHATTERED_PREFIX: [u8; 320] = [
        0x25, 0x50, 0x44, 0x46, 0x2d, 0x31, 0x2e, 0x33, 0x0a, 0x25, 0xe2, 0xe3, 0xcf, 0xd3, 0x0a,
        0x0a, 0x0a, 0x31, 0x20, 0x30, 0x20, 0x6f, 0x62, 0x6a, 0x0a, 0x3c, 0x3c, 0x2f, 0x57, 0x69,
        0x64, 0x74, 0x68, 0x20, 0x32, 0x20, 0x30, 0x20, 0x52, 0x2f, 0x48, 0x65, 0x69, 0x67, 0x68,
        0x74, 0x20, 0x33, 0x20, 0x30, 0x20, 0x52, 0x2f, 0x54, 0x79, 0x70, 0x65, 0x20, 0x34, 0x20,
        0x30, 0x20, 0x52, 0x2f, 0x53, 0x75, 0x62, 0x74, 0x79, 0x70, 0x65, 0x20, 0x35, 0x20, 0x30,
        0x20, 0x52, 0x2f, 0x46, 0x69, 0x6c, 0x74, 0x65, 0x72, 0x20, 0x36, 0x20, 0x30, 0x20, 0x52,
        0x2f, 0x43, 0x6f, 0x6c, 0x6f, 0x72, 0x53, 0x70, 0x61, 0x63, 0x65, 0x20, 0x37, 0x20, 0x30,
        0x20, 0x52, 0x2f, 0x4c, 0x65, 0x6e, 0x67, 0x74, 0x68, 0x20, 0x38, 0x20, 0x30, 0x20, 0x52,
        0x2f, 0x42, 0x69, 0x74, 0x73, 0x50, 0x65, 0x72, 0x43, 0x6f, 0x6d, 0x70, 0x6f, 0x6e, 0x65,
        0x6e, 0x74, 0x20, 0x38, 0x3e, 0x3e, 0x0a, 0x73, 0x74, 0x72, 0x65, 0x61, 0x6d, 0x0a, 0xff,
        0xd8, 0xff, 0xfe, 0x00, 0x24, 0x53, 0x48, 0x41, 0x2d, 0x31, 0x20, 0x69, 0x73, 0x20, 0x64,
        0x65, 0x61, 0x64, 0x21, 0x21, 0x21, 0x21, 0x21, 0x85, 0x2f, 0xec, 0x09, 0x23, 0x39, 0x75,
        0x9c, 0x39, 0xb1, 0xa1, 0xc6, 0x3c, 0x4c, 0x97, 0xe1, 0xff, 0xfe, 0x01, 0x73, 0x46, 0xdc,
        0x91, 0x66, 0xb6, 0x7e, 0x11, 0x8f, 0x02, 0x9a, 0xb6, 0x21, 0xb2, 0x56, 0x0f, 0xf9, 0xca,
        0x67, 0xcc, 0xa8, 0xc7, 0xf8, 0x5b, 0xa8, 0x4c, 0x79, 0x03, 0x0c, 0x2b, 0x3d, 0xe2, 0x18,
        0xf8, 0x6d, 0xb3, 0xa9, 0x09, 0x01, 0xd5, 0xdf, 0x45, 0xc1, 0x4f, 0x26, 0xfe, 0xdf, 0xb3,
        0xdc, 0x38, 0xe9, 0x6a, 0xc2, 0x2f, 0xe7, 0xbd, 0x72, 0x8f, 0x0e, 0x45, 0xbc, 0xe0, 0x46,
        0xd2, 0x3c, 0x57, 0x0f, 0xeb, 0x14, 0x13, 0x98, 0xbb, 0x55, 0x2e, 0xf5, 0xa0, 0xa8, 0x2b,
        0xe3, 0x31, 0xfe, 0xa4, 0x80, 0x37, 0xb8, 0xb5, 0xd7, 0x1f, 0x0e, 0x33, 0x2e, 0xdf, 0x93,
        0xac, 0x35, 0x00, 0xeb, 0x4d, 0xdc, 0x0d, 0xec, 0xc1, 0xa8, 0x64, 0x79, 0x0c, 0x78, 0x2c,
        0x76, 0x21, 0x56, 0x60, 0xdd, 0x30, 0x97, 0x91, 0xd0, 0x6b, 0xd0, 0xaf, 0x3f, 0x98, 0xcd,
        0xa4, 0xbc, 0x46, 0x29, 0xb1,
    ];
    const SHATTERED_PREFIX_SHA1: &str = "f92d74e3874587aaf443d1db961d4e26dde13e9c";

    #[test]
    fn test_sha1_vectors() {
        let hash = |data| hash(gix_hash::Kind::Sha1, data);
        assert_eq!(hash(b""), oid("da39a3ee5e6b4b0d3255bfef95601890afd80709"));
        assert_eq!(
            hash(b"abc"),
            oid("a9993e364706816aba3e25717850c26c9cd0d89d"),
        );
        assert_eq!(
            hash(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            oid("84983e441c3bd26ebaae4aa1f95129e5e54670f1"),
        );
    }

    #[test]
    fn test_sha256_vectors() {
        let hash = |data| hash(gix_hash::Kind::Sha256, data);
        assert_eq!(
            hash(b""),
            oid("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
        );
        assert_eq!(
            hash(b"abc"),
            oid("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
        );
        assert_eq!(
            hash(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            oid("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"),
        );
    }

    #[test]
    fn test_known_objects() {
        for (hash_kind, obj_kind, data, expected) in [
            (
                gix_hash::Kind::Sha1,
                gix_object::Kind::Blob,
                b"".as_slice(),
                "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
            ),
            (
                gix_hash::Kind::Sha1,
                gix_object::Kind::Tree,
                b"",
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            ),
            (
                gix_hash::Kind::Sha1,
                gix_object::Kind::Blob,
                b"hello world\n",
                "3b18e512dba79e4c8300dd08aeb37f8e728b8dad",
            ),
            (
                gix_hash::Kind::Sha256,
                gix_object::Kind::Blob,
                b"",
                "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813",
            ),
            (
                gix_hash::Kind::Sha256,
                gix_object::Kind::Tree,
                b"",
                "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
            ),
            (
                gix_hash::Kind::Sha256,
                gix_object::Kind::Blob,
                b"hello world\n",
                "0bd69098bd9b9cc5934a610ab65da429b525361147faa7b5b922919e9a23143d",
            ),
        ] {
            assert_eq!(
                hash_object(hash_kind, obj_kind, data).unwrap(),
                oid(expected),
            );

            let mut stream = data;
            let size = data.len().try_into().unwrap();
            assert_eq!(
                hash_object_stream(hash_kind, obj_kind, size, &mut stream).unwrap(),
                oid(expected),
            );
        }
    }

    #[test]
    fn test_incremental_updates() {
        let data = sample_data(1000);
        for hash_kind in HASH_KINDS {
            let expected = hash(hash_kind, &data);
            for chunk_len in [1, 7, 63, 64, 65, 999] {
                let mut hasher = Hasher::new(hash_kind);
                for chunk in data.chunks(chunk_len) {
                    hasher.update(chunk);
                }
                assert_eq!(hasher.finalize().unwrap(), expected);
            }
        }
    }

    #[test]
    fn test_large_object_stream() {
        let data = sample_data(200_000);
        for hash_kind in HASH_KINDS {
            let mut stream = data.as_slice();
            assert_eq!(
                hash_object_stream(hash_kind, gix_object::Kind::Blob, 200_000, &mut stream)
                    .unwrap(),
                hash_object(hash_kind, gix_object::Kind::Blob, &data).unwrap(),
            );
        }
    }

    #[test]
    fn test_truncated_object_stream() {
        for hash_kind in HASH_KINDS {
            let mut stream = b"1234".as_slice();
            let result = hash_object_stream(hash_kind, gix_object::Kind::Blob, 5, &mut stream);
            let Err(HashStreamError::Read(error)) = result else {
                panic!("unexpected result: {result:?}");
            };
            assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn test_hash_writer() {
        // Accepts only 3 bytes per call, so that writes are partial.
        struct ShortWriter(Vec<u8>);

        impl std::io::Write for ShortWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let n = buf.len().min(3);
                self.0.extend(&buf[..n]);
                Ok(n)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let data = sample_data(1000);
        for hash_kind in HASH_KINDS {
            let mut writer = HashWriter::new(ShortWriter(Vec::new()), hash_kind);
            writer.write_all(&data).unwrap();
            let (inner, digest) = writer.finish().unwrap();
            assert_eq!(inner.0, data);
            assert_eq!(digest, hash(hash_kind, &data));
        }
    }

    #[test]
    fn test_sha1_collision_detection() {
        let mut hasher = Hasher::new(gix_hash::Kind::Sha1);
        hasher.update(&SHATTERED_PREFIX);
        let error = hasher.finalize().unwrap_err();
        assert_eq!(error.digest, oid(SHATTERED_PREFIX_SHA1));

        let mut writer = HashWriter::new(Vec::new(), gix_hash::Kind::Sha1);
        writer.write_all(&SHATTERED_PREFIX).unwrap();
        let error = writer.finish().unwrap_err();
        assert_eq!(error.digest, oid(SHATTERED_PREFIX_SHA1));
    }

    fn oid(hex: &str) -> ObjectId {
        ObjectId::from_hex(hex.as_bytes()).unwrap()
    }

    fn hash(hash_kind: gix_hash::Kind, data: &[u8]) -> ObjectId {
        let mut hasher = Hasher::new(hash_kind);
        hasher.update(data);
        hasher.finalize().unwrap()
    }

    fn sample_data(len: usize) -> Vec<u8> {
        (0..=250).cycle().take(len).collect()
    }
}
