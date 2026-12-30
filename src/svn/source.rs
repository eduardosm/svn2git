use std::ffi::OsString;
use std::io::{BufRead as _, Read as _, Seek as _};
use std::path::PathBuf;

use crate::pipe;

#[derive(Debug)]
pub(crate) enum OpenError {
    MetadataFetchError {
        path: PathBuf,
        error: std::io::Error,
    },
    FileOpenError {
        path: PathBuf,
        error: std::io::Error,
    },
    FileReadError {
        path: PathBuf,
        error: std::io::Error,
    },
    FileSeekError {
        path: PathBuf,
        error: std::io::Error,
    },
    SpawnProcessError {
        arg0: OsString,
        error: std::io::Error,
    },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MetadataFetchError { path, error } => {
                write!(f, "failed to fetch metadata for {path:?}: {error}")
            }
            Self::FileOpenError { path, error } => {
                write!(f, "failed to open file {path:?}: {error}")
            }
            Self::FileReadError { path, error } => {
                write!(f, "failed to read file {path:?}: {error}")
            }
            Self::FileSeekError { path, error } => {
                write!(f, "failed to seek file {path:?}: {error}")
            }
            Self::SpawnProcessError { arg0, error } => {
                write!(f, "failed to spawn process {arg0:?}: {error}")
            }
        }
    }
}

pub(crate) enum DumpSource {
    ThreadPipe(
        std::thread::JoinHandle<Result<(), std::io::Error>>,
        std::io::BufReader<pipe::PipeReader>,
    ),
    Command(
        std::process::Child,
        std::io::BufReader<std::process::ChildStdout>,
    ),
}

impl DumpSource {
    pub(crate) fn open(path: &std::path::Path, is_remote: bool) -> Result<Self, OpenError> {
        if is_remote {
            let cmd = "svnrdump";
            let mut child = std::process::Command::new(cmd)
                .arg("dump")
                .arg(path)
                .arg("-q")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .spawn()
                .map_err(|e| OpenError::SpawnProcessError {
                    arg0: cmd.into(),
                    error: e,
                })?;
            let stdout = child.stdout.take().unwrap();
            Ok(Self::Command(child, std::io::BufReader::new(stdout)))
        } else {
            let path_meta = std::fs::metadata(path).map_err(|e| OpenError::MetadataFetchError {
                path: path.to_path_buf(),
                error: e,
            })?;
            let cmd = "svnadmin";
            if path_meta.file_type().is_dir() {
                let mut child = std::process::Command::new(cmd)
                    .arg("dump")
                    .arg(path)
                    .arg("-q")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::inherit())
                    .spawn()
                    .map_err(|e| OpenError::SpawnProcessError {
                        arg0: cmd.into(),
                        error: e,
                    })?;
                let stdout = child.stdout.take().unwrap();
                Ok(Self::Command(child, std::io::BufReader::new(stdout)))
            } else {
                let mut file = std::fs::OpenOptions::new()
                    .read(true)
                    .open(path)
                    .map_err(|e| OpenError::FileOpenError {
                        path: path.to_path_buf(),
                        error: e,
                    })?;

                const ZSTD_MAGIC: &[u8] = &[0x28, 0xB5, 0x2F, 0xFD];
                const GZIP_MAGIC: &[u8] = &[0x1F, 0x8B];
                const BZIP2_MAGIC: &[u8] = b"BZh";
                const XZ_MAGIC: &[u8] = &[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00];
                const LZ4_MAGIC: &[u8] = &[0x04, 0x22, 0x4D, 0x18];

                const HEADER_SIZE: usize = 6;

                let mut header = Vec::<u8>::with_capacity(HEADER_SIZE);
                while header.len() < HEADER_SIZE {
                    let mut buf = [0; HEADER_SIZE];
                    match file.read(&mut buf[..(HEADER_SIZE - header.len())]) {
                        Ok(0) => break,
                        Ok(n) => header.extend(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            return Err(OpenError::FileReadError {
                                path: path.to_path_buf(),
                                error: e,
                            });
                        }
                    }
                }

                file.seek(std::io::SeekFrom::Start(0))
                    .map_err(|e| OpenError::FileSeekError {
                        path: path.to_path_buf(),
                        error: e,
                    })?;

                let (pipe_read, mut pipe_write) = pipe::create();

                let joiner = std::thread::Builder::new()
                    .name("svn source".into())
                    .spawn(move || {
                        if header.starts_with(ZSTD_MAGIC) {
                            zstd::stream::copy_decode(&file, &mut pipe_write)?;
                        } else if header.starts_with(GZIP_MAGIC) {
                            decode_gzip(&file, &mut pipe_write)?;
                        } else if header.starts_with(BZIP2_MAGIC) {
                            decode_bzip2(&file, &mut pipe_write)?;
                        } else if header.starts_with(XZ_MAGIC) {
                            let mut decoder = liblzma::read::XzDecoder::new_multi_decoder(&file);
                            std::io::copy(&mut decoder, &mut pipe_write)?;
                        } else if header.starts_with(LZ4_MAGIC) {
                            decode_lz4(&file, &mut pipe_write)?;
                        } else {
                            std::io::copy(&mut file, &mut pipe_write)?;
                        }
                        Ok(())
                    })
                    .expect("failed to spawn thread");

                Ok(Self::ThreadPipe(joiner, std::io::BufReader::new(pipe_read)))
            }
        }
    }

    pub(crate) fn close(self) -> Result<(), std::io::Error> {
        match self {
            Self::ThreadPipe(joiner, pipe) => {
                drop(pipe);
                match joiner.join() {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(e),
                    Err(e) => {
                        std::panic::resume_unwind(e);
                    }
                }
            }
            Self::Command(mut child, _) => {
                let exit_code = child.wait()?;
                if exit_code.success() {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!(
                        "process finished code {exit_code}"
                    )))
                }
            }
        }
    }

    pub(crate) fn stream(&mut self) -> &mut dyn std::io::BufRead {
        match self {
            Self::ThreadPipe(_, pipe) => pipe,
            Self::Command(_, stdout) => stdout,
        }
    }
}

/// Decodes all the members of a gzip file.
///
/// Zero padding is skipped, both between members and at the end of the file.
/// Any other data that is not a member is an error.
fn decode_gzip(
    source: impl std::io::Read,
    dest: &mut pipe::PipeWriter,
) -> Result<(), std::io::Error> {
    let mut source = std::io::BufReader::new(source);
    loop {
        let mut decoder = flate2::bufread::GzDecoder::new(&mut source);
        std::io::copy(&mut decoder, dest)?;
        if !skip_zero_padding(&mut source)? {
            return Ok(());
        }
    }
}

/// Decodes all the streams of a bzip2 file.
///
/// Zero padding is skipped, both between streams and at the end of the file. If
/// a stream is followed by any other data that is not a stream, the rest of the
/// file is ignored with a warning.
fn decode_bzip2(
    source: impl std::io::Read,
    dest: &mut pipe::PipeWriter,
) -> Result<(), std::io::Error> {
    let mut source = std::io::BufReader::new(source);
    let mut is_first = true;
    loop {
        let mut decoder = bzip2::bufread::BzDecoder::new(&mut source);
        if let Err(e) = std::io::copy(&mut decoder, dest) {
            let is_bad_magic = e
                .get_ref()
                .and_then(|e| e.downcast_ref::<bzip2::Error>())
                .is_some_and(|e| *e == bzip2::Error::DataMagic);
            if is_first || !is_bad_magic {
                return Err(e);
            }
            tracing::warn!("ignoring trailing garbage after bzip2 stream");
            return Ok(());
        }
        is_first = false;
        if !skip_zero_padding(&mut source)? {
            return Ok(());
        }
    }
}

/// Decodes all the frames of an LZ4 file, except skippable frames, whose
/// contents are discarded.
fn decode_lz4(
    source: impl std::io::Read,
    dest: &mut pipe::PipeWriter,
) -> Result<(), std::io::Error> {
    let source = std::io::BufReader::new(source);
    let mut decoder = lz4_flex::frame::FrameDecoder::new(source);
    // The decoder returns `Ok(0)` after each frame, but also after an empty
    // block inside a frame. Reading once more at the end of the file fails if
    // the last frame is not complete.
    let mut at_eof = false;
    while !at_eof {
        at_eof = decoder.get_mut().fill_buf()?.is_empty();
        if let Err(e) = std::io::copy(&mut decoder, dest) {
            let Some(&lz4_flex::frame::Error::SkippableFrame(len)) =
                e.get_ref().and_then(|e| e.downcast_ref())
            else {
                return Err(e);
            };
            // The decoder has read the header of the skippable frame, but not
            // its contents.
            let len = u64::from(len);
            let mut contents = decoder.get_mut().take(len);
            if std::io::copy(&mut contents, &mut std::io::sink())? != len {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
        }
    }
    Ok(())
}

/// Skips zero bytes and returns whether there is any data after them.
fn skip_zero_padding(source: &mut impl std::io::BufRead) -> Result<bool, std::io::Error> {
    loop {
        let buf = source.fill_buf()?;
        if buf.is_empty() {
            return Ok(false);
        }
        let buf_len = buf.len();
        let num_zeros = buf.iter().position(|&b| b != 0).unwrap_or(buf_len);
        source.consume(num_zeros);
        if num_zeros != buf_len {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::{decode_bzip2, decode_gzip, decode_lz4};
    use crate::pipe;

    type Decode = fn(&[u8], &mut pipe::PipeWriter) -> Result<(), std::io::Error>;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn bzip2(data: &[u8]) -> Vec<u8> {
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn lz4(data: &[u8]) -> Vec<u8> {
        let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn lz4_skippable(contents: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x50, 0x2A, 0x4D, 0x18];
        frame.extend(u32::try_from(contents.len()).unwrap().to_le_bytes());
        frame.extend(contents);
        frame
    }

    /// Returns the decoded data, which must fit in the buffer of a pipe, along
    /// with the result of `decode`.
    fn run_decode(decode: Decode, source: &[u8]) -> (Vec<u8>, Result<(), std::io::Error>) {
        let (mut pipe_read, mut pipe_write) = pipe::create();
        let result = decode(source, &mut pipe_write);
        drop(pipe_write);

        let mut decoded = Vec::new();
        pipe_read.read_to_end(&mut decoded).unwrap();
        (decoded, result)
    }

    #[test]
    fn test_gzip_zero_padding() {
        let zeros = vec![0; 20000];
        let source = [gzip(b"abc"), zeros.clone(), gzip(b"def"), zeros].concat();

        let (decoded, result) = run_decode(|s, d| decode_gzip(s, d), &source);
        result.unwrap();
        assert_eq!(decoded, b"abcdef");
    }

    #[test]
    fn test_gzip_trailing_garbage() {
        let source = [gzip(b"abc"), b"some garbage".to_vec()].concat();

        let (_, result) = run_decode(|s, d| decode_gzip(s, d), &source);
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn test_bzip2_trailing_garbage() {
        let source = [
            bzip2(b"abc"),
            vec![0; 20000],
            bzip2(b"def"),
            b"some garbage".to_vec(),
        ]
        .concat();

        let (decoded, result) = run_decode(|s, d| decode_bzip2(s, d), &source);
        result.unwrap();
        assert_eq!(decoded, b"abcdef");

        // Without a valid stream before it, it is an error.
        let (_, result) = run_decode(|s, d| decode_bzip2(s, d), b"some garbage");
        result.unwrap_err();
    }

    #[test]
    fn test_truncated_last_stream() {
        let formats: [(fn(&[u8]) -> Vec<u8>, Decode); 3] = [
            (gzip, |s, d| decode_gzip(s, d)),
            (bzip2, |s, d| decode_bzip2(s, d)),
            (lz4, |s, d| decode_lz4(s, d)),
        ];
        for (encode, decode) in formats {
            let first = encode(b"abc");
            let source = [first.clone(), encode(b"def")].concat();
            for len in (first.len() + 1)..source.len() {
                let (_, result) = run_decode(decode, &source[..len]);
                assert_eq!(
                    result.unwrap_err().kind(),
                    std::io::ErrorKind::UnexpectedEof,
                );
            }
        }
    }

    #[test]
    fn test_lz4_skippable_frames() {
        let source = [
            lz4(b"abc"),
            lz4_skippable(&[1; 20000]),
            lz4_skippable(b""),
            lz4(b"def"),
            lz4_skippable(b""),
            lz4_skippable(b"end"),
        ]
        .concat();

        let (decoded, result) = run_decode(|s, d| decode_lz4(s, d), &source);
        result.unwrap();
        assert_eq!(decoded, b"abcdef");

        let source = [lz4(b"abc"), lz4_skippable(b"")].concat();
        let (decoded, result) = run_decode(|s, d| decode_lz4(s, d), &source);
        result.unwrap();
        assert_eq!(decoded, b"abc");
    }

    #[test]
    fn test_lz4_truncated_skippable_frame() {
        let first = lz4(b"abc");
        for contents in [b"".as_slice(), b"contents"] {
            let source = [first.clone(), lz4_skippable(contents)].concat();
            for len in (first.len() + 1)..source.len() {
                let (_, result) = run_decode(|s, d| decode_lz4(s, d), &source[..len]);
                assert_eq!(
                    result.unwrap_err().kind(),
                    std::io::ErrorKind::UnexpectedEof,
                );
            }
        }
    }

    #[test]
    fn test_lz4_truncated_after_empty_block() {
        let end_mark_len = 4;
        let mut source = lz4(b"abc");
        source.truncate(source.len() - end_mark_len);
        // Compressed block of length 1 that decodes to nothing.
        source.extend([1, 0, 0, 0, 0]);

        let (decoded, result) = run_decode(|s, d| decode_lz4(s, d), &source);
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof,
        );
        assert_eq!(decoded, b"abc");
    }
}
