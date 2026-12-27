//! The bytes that the app answers with, and where they stop.

use std::fmt;

use crate::dst::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// All bytes, then a close.
    Whole,
    /// This many bytes, then a close.
    Cut(usize),
    /// This many bytes, then a reset, as from a process that crashed.
    Reset(usize),
    /// This many bytes, and then the connection stays open.
    Hang(usize),
}

pub struct Answer {
    pub status: u16,
    pub bytes: Vec<u8>,
    pub fate: Fate,
}

/// Printed without its padding, which can be megabytes.
impl fmt::Display for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown = String::from_utf8_lossy(&self.bytes[..self.bytes.len().min(400)]).into_owned();
        write!(f, "{:?} of {} bytes: {shown:?}", self.fate, self.bytes.len())
    }
}

/// A body over the frame limit of the proxies, which also bounds what they parse.
const LARGE: usize = (4 << 20) + 1;

impl Answer {
    pub fn is_whole(&self) -> bool {
        self.fate == Fate::Whole
    }

    /// The bytes that the app sends.
    pub fn sent(&self) -> &[u8] {
        match self.fate {
            Fate::Whole => &self.bytes,
            Fate::Cut(end) | Fate::Reset(end) | Fate::Hang(end) => &self.bytes[..end],
        }
    }

    pub fn new(rng: &mut Rng, method: &str) -> Self {
        let status = *rng.pick(&[200, 200, 200, 200, 201, 204, 302, 304, 404, 500, 503]);
        let mut bytes = Vec::new();
        // Where a head or a chunk ends: the cuts that are the easiest to miss.
        let mut marks = vec![0];
        if rng.chance(20) {
            for _ in 0..rng.between(1, 2) {
                let interim = rng.pick(&["100 Continue", "102 Processing", "103 Early Hints"]);
                bytes.extend(format!("HTTP/1.1 {interim}\r\nlink: </a.css>\r\n\r\n").bytes());
                marks.push(bytes.len());
            }
        }
        bytes.extend(format!("HTTP/1.1 {status} X\r\n").bytes());
        marks.push(bytes.len());
        match rng.below(20) {
            // More headers than the proxies parse, and a value that is not UTF-8.
            0 => (0..140).for_each(|i| bytes.extend(format!("x-{i}: v\r\n").bytes())),
            1 => bytes.extend(b"x-name: caf\xe9\r\n"),
            _ => {}
        }
        let len = if rng.chance(1) { LARGE } else { rng.below(300) };
        let bodiless = method == "HEAD" || matches!(status, 204 | 304);
        let framing = rng.below(5);
        match framing {
            0 | 1 => bytes.extend(format!("Content-Length: {len}\r\n").bytes()),
            2 | 3 => {
                let coding = rng.pick(&["chunked", "Chunked", "gzip, chunked"]);
                bytes.extend(format!("transfer-encoding: {coding}\r\n").bytes());
            }
            _ => {}
        }
        bytes.extend(b"\r\n");
        marks.push(bytes.len());
        let head = bytes.len();
        match framing {
            _ if bodiless => {}
            2 | 3 => chunks(rng, len, &mut bytes, &mut marks),
            _ => bytes.resize(head + len, b'x'),
        }
        // A close is the only end mark of a body without framing, so a cut there looks whole to
        // every client. Its last sure cut is in the head.
        let unframed = framing == 4 && !bodiless;
        let last_cut = if unframed { head } else { bytes.len() } - 1;
        let mut upto = |last: usize| {
            let marks: Vec<usize> = marks.iter().copied().filter(|m| *m <= last).collect();
            if rng.chance(50) { *rng.pick(&marks) } else { rng.between(0, last) }
        };
        let (cut, any) = (upto(last_cut), upto(bytes.len()));
        let fate = match rng.below(20) {
            0..9 => Fate::Whole,
            // macOS can lose a reset behind megabytes of unread data, and the replay then ends
            // only at its timeout.
            14..16 if len < LARGE => Fate::Reset(any),
            9..16 => Fate::Cut(cut),
            _ => Fate::Hang(any),
        };
        Self { status, bytes, fate }
    }
}

fn chunks(rng: &mut Rng, len: usize, bytes: &mut Vec<u8>, marks: &mut Vec<usize>) {
    let mut left = len;
    while left > 0 {
        let size = if left > 300 { left } else { rng.between(1, left) };
        let extension = if rng.chance(10) { ";a=b" } else { "" };
        bytes.extend(format!("{size:x}{extension}\r\n").bytes());
        bytes.resize(bytes.len() + size, b'x');
        bytes.extend(b"\r\n");
        marks.push(bytes.len());
        left -= size;
    }
    bytes.extend(b"0\r\n");
    marks.push(bytes.len());
    if rng.chance(20) {
        bytes.extend(b"x-sum: 1\r\n");
        marks.push(bytes.len());
    }
    bytes.extend(b"\r\n");
}
