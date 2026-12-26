//! OSC 52 text writes, Kitty OSC 5522 read responses and single-use paste events.
//!
//! All bytes returned to the PTY other than fixed metadata and filtered IDs
//! are base64. Clipboard data is copied into an immutable snapshot when the
//! user explicitly pastes, so later requests from the application never touch
//! the live clipboard.

use std::io::{self, Read};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use smithay_clipboard::Clipboard;
use wl_clipboard_rs::paste::{
    ClipboardType, Error as ClipboardError, MimeType, Seat, get_contents, get_mime_types_ordered,
};

mod worker;
pub(crate) use worker::{ClipboardWorker, WorkerResult};

const PREFIX: &[u8] = b"\x1b]5522;type=read:status=";
const ST: &[u8] = b"\x1b\\";
const TYPES: [&str; 5] = [
    "text/plain",
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
];
const PNG_INDEX: usize = 1;
const FULL_CAPTURE_ORDER: [usize; 5] = [0, PNG_INDEX, 2, 3, 4];
const PNG_CAPTURE_ORDER: [usize; 1] = [PNG_INDEX];
const MAX_DATA_BYTES: usize = 8 * 1024 * 1024;
const DATA_CHUNK: usize = 4095;
const BATCH_TARGET: usize = 32 * 1024;
const GRANT_TTL: Duration = Duration::from_secs(5);
/// Monotonic capture/read deadline for OSC 5522 snapshot acquisition.
pub(crate) const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
/// UI deadline for accepting the worker result; slightly after the read
/// deadline so a partially captured (e.g. text-only) snapshot can still win.
pub(crate) const CAPTURE_UI_TIMEOUT: Duration =
    CAPTURE_TIMEOUT.saturating_add(Duration::from_millis(250));
/// Monotonic deadline for the plain-text clipboard fallback request.
pub(crate) const PLAIN_PASTE_TIMEOUT: Duration = Duration::from_secs(2);

/// Accept focused text writes only. OSC 52 queries never read the clipboard.
pub(crate) fn osc52_copy(payload: &[u8], focused: bool) -> Option<(String, bool)> {
    if !focused {
        return None;
    }
    let separator = payload.iter().position(|&b| b == b';')?;
    let primary = match &payload[..separator] {
        b"" | b"c" | b"s" => false,
        b"p" => true,
        _ => return None,
    };
    let data = &payload[separator + 1..];
    if data.is_empty() || data == b"?" {
        return None;
    }
    let engine = if data.len().is_multiple_of(4) {
        &STANDARD
    } else {
        &STANDARD_NO_PAD
    };
    let bytes = engine.decode(data).ok()?;
    if bytes.len() > crate::parser::OSC52_MAX_BYTES {
        return None;
    }
    Some((String::from_utf8(bytes).ok()?, primary))
}

// Keep the exact spelling advertised by the source, in preference order.
const TEXT_TYPES: [&str; 8] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain;charset=UTF-8",
    "text/plain; charset=utf-8",
    "text/plain; charset=UTF-8",
    "text/plain",
    "TEXT",
    "STRING",
];

type Mask = u8;

#[derive(Default)]
pub(crate) struct Snapshot {
    primary: bool,
    data: [Option<Vec<u8>>; TYPES.len()],
}

impl Snapshot {
    fn mask(&self) -> Mask {
        let mut available = 0;
        for (index, data) in self.data.iter().enumerate() {
            if data.as_ref().is_some_and(|data| !data.is_empty()) {
                available |= 1 << index;
            }
        }
        available
    }
}

struct Grant {
    password: [u8; 32],
    expires: Instant,
    primary: bool,
}

impl Grant {
    fn issue(primary: bool) -> Option<Self> {
        let mut random = [0u8; 18];
        getrandom::fill(&mut random).ok()?;
        // Yazi expects UTF-8 after decoding the OSC 5522 pw field. Use a
        // printable token, then encode it for the wire.
        let mut token = [0u8; 24];
        STANDARD.encode_slice(random, &mut token).ok()?;
        let mut password = [0u8; 32];
        STANDARD.encode_slice(token, &mut password).ok()?;
        Some(Self {
            password,
            expires: Instant::now() + GRANT_TTL,
            primary,
        })
    }

    fn matches(&self, request: &Request<'_>, now: Instant) -> bool {
        now < self.expires
            && self.primary == request.primary
            && request.named
            && constant_time_eq(&self.password, request.password)
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (&left, &right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

#[derive(Clone)]
struct Id {
    bytes: [u8; 64],
    len: usize,
}

impl Default for Id {
    fn default() -> Self {
        Self {
            bytes: [0; 64],
            len: 0,
        }
    }
}

impl Id {
    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

struct Request<'a> {
    primary: bool,
    named: bool,
    password: &'a [u8],
    list: bool,
    wanted: Mask,
    id: Id,
}

impl<'a> Request<'a> {
    fn decode<'b>(input: &[u8], buffer: &'b mut [u8; 512]) -> Option<&'b [u8]> {
        let len = STANDARD.decode_slice(input, buffer).ok()?;
        if len == 0 {
            return None;
        }
        Some(&buffer[..len])
    }

    fn parse(packet: &'a [u8]) -> Option<Self> {
        let semicolon = packet.iter().position(|&byte| byte == b';')?;
        let header = &packet[..semicolon];
        let encoded_payload = &packet[semicolon + 1..];
        let mut request = Self {
            primary: false,
            named: false,
            password: &[],
            list: false,
            wanted: 0,
            id: Id::default(),
        };
        let mut buffer = [0u8; 512];
        let mut read = false;
        for field in header.split(|&byte| byte == b':') {
            if field == b"type=read" {
                read = true;
            } else if let Some(location) = field.strip_prefix(b"loc=") {
                if location != b"primary" {
                    return None;
                }
                request.primary = true;
            } else if let Some(password) = field.strip_prefix(b"pw=") {
                request.password = password;
            } else if let Some(name) = field.strip_prefix(b"name=") {
                let name = Self::decode(name, &mut buffer)?;
                request.named = std::str::from_utf8(name).is_ok();
            } else if let Some(id) = field.strip_prefix(b"id=") {
                for &byte in id {
                    if !byte.is_ascii_alphanumeric() && !b"-_+.".contains(&byte) {
                        continue;
                    }
                    if request.id.len == request.id.bytes.len() {
                        return None;
                    }
                    request.id.bytes[request.id.len] = byte;
                    request.id.len += 1;
                }
            } else if field.starts_with(b"status=") {
                return None;
            }
        }
        if !read {
            return None;
        }
        let payload = Self::decode(encoded_payload, &mut buffer)?;
        request.list = payload == b".";
        for word in payload
            .split(|&byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
            .filter(|word| !word.is_empty())
        {
            request.wanted |= mask(word);
        }
        Some(request)
    }
}

fn mask(name: &[u8]) -> Mask {
    let mut available = 0;
    for (index, mime) in TYPES.iter().enumerate() {
        if name == mime.as_bytes() {
            available |= 1 << index;
        }
    }
    available
}

fn push_header(out: &mut Vec<u8>, status: &[u8], id: &Id) {
    out.extend_from_slice(PREFIX);
    out.extend_from_slice(status);
    if !id.is_empty() {
        out.extend_from_slice(b":id=");
        out.extend_from_slice(id.as_bytes());
    }
}

fn push_result(out: &mut Vec<u8>, id: &Id, status: &[u8]) {
    push_header(out, status, id);
    out.extend_from_slice(ST);
}

fn push_data(out: &mut Vec<u8>, id: &Id, mime: &[u8], data: &[u8]) {
    out.extend_from_slice(PREFIX);
    out.extend_from_slice(b"DATA:mime=");
    out.extend_from_slice(STANDARD.encode(mime).as_bytes());
    if !id.is_empty() {
        out.extend_from_slice(b":id=");
        out.extend_from_slice(id.as_bytes());
    }
    out.push(b';');
    out.extend_from_slice(STANDARD.encode(data).as_bytes());
    out.extend_from_slice(ST);
}

fn write_list(out: &mut Vec<u8>, id: &Id, available: Mask, grant: Option<&Grant>) {
    push_header(out, b"OK", id);
    if let Some(grant) = grant {
        if grant.primary {
            out.extend_from_slice(b":loc=primary");
        }
        out.extend_from_slice(b":pw=");
        out.extend_from_slice(&grant.password);
    }
    out.extend_from_slice(ST);

    let mut names = Vec::new();
    for (index, mime) in TYPES.iter().enumerate() {
        if available & (1 << index) == 0 {
            continue;
        }
        if !names.is_empty() {
            names.push(b' ');
        }
        names.extend_from_slice(mime.as_bytes());
    }
    push_data(out, id, b".", &names);
    push_result(out, id, b"DONE");
}

struct Reply {
    id: Id,
    remaining: Mask,
    offset: usize,
}

/// Paste authorization, immutable clipboard snapshot, and chunked reply state.
#[derive(Default)]
pub struct Paste {
    snapshot: Snapshot,
    cached_primary: Option<bool>,
    cached_mask: Mask,
    grant: Option<Grant>,
    reply: Option<Reply>,
}

impl Paste {
    pub(crate) fn transferring(&self) -> bool {
        (self.grant.is_some() && self.cached_mask != 0) || self.busy()
    }

    pub(crate) fn busy(&self) -> bool {
        self.reply.is_some()
    }

    /// Install a capture produced by the background clipboard worker and
    /// return the unsolicited OSC 5522 list response with its single-use
    /// password. Authorization and install stay on the UI thread.
    pub(crate) fn install(&mut self, snapshot: Snapshot) -> Option<Vec<u8>> {
        if self.reply.is_some() {
            return None;
        }
        let grant = Grant::issue(snapshot.primary)?;
        let available = snapshot.mask();
        let mut out = Vec::new();
        write_list(&mut out, &Id::default(), available, Some(&grant));
        self.cached_primary = Some(snapshot.primary);
        self.cached_mask = available;
        self.snapshot = snapshot;
        self.grant = Some(grant);
        Some(out)
    }

    fn offered(&self, primary: bool) -> Mask {
        if self.cached_primary == Some(primary) {
            self.cached_mask
        } else {
            0
        }
    }

    fn release(&mut self) {
        self.grant = None;
        self.reply = None;
        self.snapshot = Snapshot::default();
    }

    /// Return the pending authorization expiry for the UI wakeup timer.
    pub fn expires_at(&self) -> Option<Instant> {
        self.grant.as_ref().map(|grant| grant.expires)
    }

    /// Release expired authorization data at `now`.
    ///
    /// An already authorized transfer keeps its snapshot until `pump`
    /// completes, so its timeout never truncates the response.
    pub fn expire(&mut self, now: Instant) {
        if self
            .grant
            .as_ref()
            .is_some_and(|grant| now >= grant.expires)
        {
            self.grant = None;
            if self.reply.is_none() {
                self.snapshot = Snapshot::default();
            }
        }
    }

    /// Handle an OSC 5522 payload (after the `5522;` prefix) or a `None`
    /// revocation notification from the terminal parser.
    pub fn packet(
        &mut self,
        payload: Option<&[u8]>,
        enabled: bool,
        focused: bool,
        out: &mut Vec<u8>,
    ) {
        let Some(payload) = payload else {
            self.revoke();
            return;
        };
        if !focused {
            self.revoke();
            if let Some(request) = Request::parse(payload) {
                push_result(out, &request.id, b"EPERM");
            }
            return;
        }
        let Some(request) = Request::parse(payload) else {
            return;
        };
        let now = Instant::now();
        self.expire(now);
        if !enabled {
            self.release();
            if request.list {
                let available = self.offered(request.primary);
                write_list(out, &request.id, available, None);
            } else {
                push_result(out, &request.id, b"EPERM");
            }
            return;
        }
        if self.reply.is_some() {
            push_result(out, &request.id, b"EBUSY");
            return;
        }
        if request.list {
            let available = self.offered(request.primary);
            write_list(out, &request.id, available, None);
            return;
        }

        let authorized = self
            .grant
            .as_ref()
            .is_some_and(|grant| grant.matches(&request, now));
        if !authorized {
            push_result(out, &request.id, b"EPERM");
            return;
        }
        self.grant = None;

        let available = self.snapshot.mask();
        let remaining = request.wanted & available;
        push_result(out, &request.id, b"OK");
        if remaining == 0 {
            self.snapshot = Snapshot::default();
            push_result(out, &request.id, b"DONE");
            return;
        }
        self.reply = Some(Reply {
            id: request.id,
            remaining,
            offset: 0,
        });
    }

    /// Revoke any outstanding password, snapshot, and pending transfer.
    pub fn revoke(&mut self) {
        self.release();
        self.cached_primary = None;
        self.cached_mask = 0;
    }

    /// Encode and send one bounded batch of reply packets.
    ///
    /// Returns whether more data (or a retry after `send` returned false)
    /// remains, so the UI loop can wake itself again.
    pub fn pump(&mut self, mut send: impl FnMut(Vec<u8>) -> bool) -> bool {
        if self.reply.is_none() {
            return false;
        }
        let mut batch = Vec::new();
        let checkpoint;
        let mut finished = false;
        {
            let Some(reply) = self.reply.as_mut() else {
                return false;
            };
            checkpoint = (reply.remaining, reply.offset);
            loop {
                if reply.remaining == 0 {
                    push_result(&mut batch, &reply.id, b"DONE");
                    finished = true;
                    break;
                }
                if !batch.is_empty() && batch.len() >= BATCH_TARGET {
                    break;
                }
                let index = reply.remaining.trailing_zeros() as usize;
                let data = self.snapshot.data[index].as_deref().unwrap_or_default();
                let end = (reply.offset + DATA_CHUNK).min(data.len());
                let chunk = &data[reply.offset..end];
                push_data(&mut batch, &reply.id, TYPES[index].as_bytes(), chunk);
                reply.offset = end;
                if end >= data.len() {
                    reply.remaining &= !(1 << index);
                    reply.offset = 0;
                }
            }
        }
        if !send(batch) {
            if let Some(reply) = self.reply.as_mut() {
                reply.remaining = checkpoint.0;
                reply.offset = checkpoint.1;
            }
            return true;
        }
        if finished {
            self.reply = None;
            self.snapshot = Snapshot::default();
            false
        } else {
            true
        }
    }
}

fn preferred_text(offered: &[String]) -> Option<&'static str> {
    TEXT_TYPES
        .iter()
        .copied()
        .find(|candidate| offered.iter().any(|mime| mime == candidate))
}

fn capture_order(png_only: bool) -> &'static [usize] {
    if png_only {
        &PNG_CAPTURE_ORDER
    } else {
        &FULL_CAPTURE_ORDER
    }
}

/// Capture an immutable selection snapshot on the clipboard worker thread.
///
/// The caller supplies an absolute monotonic deadline and an activity check.
/// `None` means cancelled/expired or a PNG-only request with no PNG;
/// non-PNG-only failures fall back to text when data-control is unavailable.
fn capture(
    clipboard: &Clipboard,
    primary: bool,
    png_only: bool,
    deadline: Instant,
    active: impl Fn() -> bool,
) -> Option<Snapshot> {
    if !active() || Instant::now() >= deadline {
        return None;
    }
    let clipboard_type = if primary {
        ClipboardType::Primary
    } else {
        ClipboardType::Regular
    };
    let offered = match get_mime_types_ordered(clipboard_type, Seat::Unspecified) {
        Ok(offered) => {
            if !active() || Instant::now() >= deadline {
                return None;
            }
            offered
        }
        Err(error) => {
            if png_only {
                return None;
            }
            let snapshot = match error {
                ClipboardError::MissingProtocol { .. }
                | ClipboardError::PrimarySelectionUnsupported => {
                    let result = if primary {
                        clipboard.load_primary()
                    } else {
                        clipboard.load()
                    };
                    if !active() || Instant::now() >= deadline {
                        return None;
                    }
                    fallback_snapshot(primary, result)
                }
                _ => Snapshot::default(),
            };
            let mut snapshot = snapshot;
            snapshot.primary = primary;
            return Some(snapshot);
        }
    };
    capture_offered(
        clipboard_type,
        primary,
        png_only,
        &offered,
        deadline,
        &active,
    )
}

fn fallback_snapshot(primary: bool, result: io::Result<String>) -> Snapshot {
    let mut snapshot = Snapshot {
        primary,
        ..Snapshot::default()
    };
    if let Ok(text) = result {
        let data = text.into_bytes();
        if !data.is_empty() && data.len() <= MAX_DATA_BYTES {
            snapshot.data[0] = Some(data);
        }
    }
    snapshot
}

fn capture_offered<F: Fn() -> bool>(
    clipboard_type: ClipboardType,
    primary: bool,
    png_only: bool,
    offered: &[String],
    deadline: Instant,
    active: &F,
) -> Option<Snapshot> {
    let has_png = offered.iter().any(|mime| mime == TYPES[PNG_INDEX]);
    if png_only && !has_png {
        return None;
    }
    let mut snapshot = Snapshot {
        primary,
        ..Snapshot::default()
    };
    for &index in capture_order(png_only) {
        if !active() || Instant::now() >= deadline {
            break;
        }
        let spelling = if index == 0 {
            let Some(spelling) = preferred_text(offered) else {
                continue;
            };
            spelling
        } else {
            if !offered.iter().any(|mime| mime == TYPES[index]) {
                continue;
            }
            TYPES[index]
        };
        let data = match get_contents(
            clipboard_type,
            Seat::Unspecified,
            MimeType::Specific(spelling),
        ) {
            Ok((pipe, _)) => {
                if !active() {
                    return None;
                }
                read_limited_if(pipe, deadline, MAX_DATA_BYTES, active)
            }
            Err(_) => None,
        };
        if !active() {
            return None;
        }
        match data {
            Some(data) if !data.is_empty() => snapshot.data[index] = Some(data),
            _ if png_only && index == PNG_INDEX => return None,
            _ => {}
        }
    }
    if png_only && snapshot.data[PNG_INDEX].is_none() {
        return None;
    }
    Some(snapshot)
}

#[cfg(test)]
fn read_limited<R: Read + AsFd>(reader: R, deadline: Instant, limit: usize) -> Option<Vec<u8>> {
    read_limited_if(reader, deadline, limit, &|| true)
}

fn read_limited_if<R: Read + AsFd, F: Fn() -> bool>(
    mut reader: R,
    deadline: Instant,
    limit: usize,
    active: &F,
) -> Option<Vec<u8>> {
    let flags = fcntl_getfl(&reader).ok()?;
    fcntl_setfl(&reader, flags | OFlags::NONBLOCK).ok()?;
    let mut data = Vec::with_capacity(limit.min(64 * 1024));
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if !active() || Instant::now() >= deadline {
            return None;
        }
        match reader.read(&mut buffer) {
            Ok(0) => return Some(data),
            Ok(count) => {
                if data.len().checked_add(count)? > limit {
                    return None;
                }
                data.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline || !active() {
                    return None;
                }
                let wait = (deadline - now).min(Duration::from_millis(50));
                let timeout = Timespec {
                    tv_sec: wait.as_secs() as i64,
                    tv_nsec: i64::from(wait.subsec_nanos()),
                };
                let mut fds = [PollFd::new(
                    &reader,
                    PollFlags::IN | PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL,
                )];
                match poll(&mut fds, Some(&timeout)) {
                    Ok(_) => {
                        if !active() {
                            return None;
                        }
                    }
                    Err(Errno::INTR) => {}
                    Err(_) => return None,
                }
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_accepts_clipboard_and_primary_writes_while_focused() {
        for target in ["", "c", "s", "p"] {
            for engine in [STANDARD, STANDARD_NO_PAD] {
                let text = "你好\nxt\n";
                let packet = format!("{target};{}", engine.encode(text));
                assert_eq!(
                    osc52_copy(packet.as_bytes(), true),
                    Some((text.to_owned(), target == "p"))
                );
                assert_eq!(osc52_copy(packet.as_bytes(), false), None);
            }
        }
    }

    #[test]
    fn osc52_ignores_queries_bad_targets_malformed_base64_and_non_utf8() {
        for packet in [
            "c;?", "p;?", "c;", "c", "x;YQ==", "c;ab!!", "c;/w==", "c;YQ=",
        ] {
            assert_eq!(osc52_copy(packet.as_bytes(), true), None, "{packet}");
        }
    }

    const NAME: &[u8] = b"UGFzdGUgZXZlbnQ=";

    fn fake(primary: bool, parts: &[(usize, &[u8])]) -> Snapshot {
        let mut snapshot = Snapshot {
            primary,
            ..Snapshot::default()
        };
        for &(index, data) in parts {
            snapshot.data[index] = Some(data.to_vec());
        }
        snapshot
    }

    fn begin_fake(primary: bool, parts: &[(usize, &[u8])]) -> (Paste, Vec<u8>) {
        let mut paste = Paste::default();
        let response = paste.install(fake(primary, parts)).unwrap();
        (paste, response)
    }

    fn grant_password(paste: &Paste) -> String {
        String::from_utf8(paste.grant.as_ref().unwrap().password.to_vec()).unwrap()
    }

    fn request(paste: &Paste, primary: bool, id: &str, wanted: &str) -> Vec<u8> {
        let mut packet = Vec::new();
        if !id.is_empty() {
            packet.extend_from_slice(b"id=");
            packet.extend_from_slice(id.as_bytes());
            packet.push(b':');
        }
        packet.extend_from_slice(b"type=read");
        if primary {
            packet.extend_from_slice(b":loc=primary");
        }
        packet.extend_from_slice(b":pw=");
        packet.extend_from_slice(grant_password(paste).as_bytes());
        packet.extend_from_slice(b":name=");
        packet.extend_from_slice(NAME);
        packet.push(b';');
        packet.extend_from_slice(STANDARD.encode(wanted).as_bytes());
        packet
    }

    fn feed(paste: &mut Paste, packet: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        paste.packet(Some(packet), true, true, &mut out);
        out
    }

    fn result(id: &str, status: &str) -> Vec<u8> {
        let mut out = PREFIX.to_vec();
        out.extend_from_slice(status.as_bytes());
        if !id.is_empty() {
            out.extend_from_slice(b":id=");
            out.extend_from_slice(id.as_bytes());
        }
        out.extend_from_slice(ST);
        out
    }

    fn data(id: &str, mime: &str, data: &[u8]) -> Vec<u8> {
        let mut out = PREFIX.to_vec();
        out.extend_from_slice(b"DATA:mime=");
        out.extend_from_slice(STANDARD.encode(mime.as_bytes()).as_bytes());
        if !id.is_empty() {
            out.extend_from_slice(b":id=");
            out.extend_from_slice(id.as_bytes());
        }
        out.push(b';');
        out.extend_from_slice(STANDARD.encode(data).as_bytes());
        out.extend_from_slice(ST);
        out
    }

    fn list(id: &str, names: &str) -> Vec<u8> {
        let mut out = result(id, "OK");
        out.extend_from_slice(&data(id, ".", names.as_bytes()));
        out.extend_from_slice(&result(id, "DONE"));
        out
    }

    fn with_st(packet: &[u8]) -> Vec<u8> {
        let mut out = packet.to_vec();
        out.extend_from_slice(ST);
        out
    }

    fn pump_all(paste: &mut Paste) -> (Vec<Vec<u8>>, Vec<u8>) {
        let mut batches = Vec::new();
        let mut all = Vec::new();
        loop {
            let more = paste.pump(|batch| {
                all.extend_from_slice(&batch);
                batches.push(batch);
                true
            });
            if !more {
                return (batches, all);
            }
        }
    }

    fn packets(bytes: &[u8]) -> Vec<&[u8]> {
        let mut result = Vec::new();
        let mut start = 0;
        let mut index = 0;
        while index + 1 < bytes.len() {
            if bytes[index] == 0x1b && bytes[index + 1] == b'\\' {
                result.push(&bytes[start..index]);
                index += 2;
                start = index;
            } else {
                index += 1;
            }
        }
        assert_eq!(start, bytes.len(), "unterminated packet in {bytes:?}");
        result
    }

    #[test]
    fn begin_issues_a_password_bound_to_the_selection() {
        let (paste, response) = begin_fake(false, &[(0, b"hello"), (1, &[1, 2, 3])]);
        let password = grant_password(&paste);

        let mut expected = Vec::new();
        expected.extend_from_slice(PREFIX);
        expected.extend_from_slice(b"OK:pw=");
        expected.extend_from_slice(password.as_bytes());
        expected.extend_from_slice(ST);
        expected.extend_from_slice(&data("", ".", b"text/plain image/png"));
        expected.extend_from_slice(&result("", "DONE"));
        assert_eq!(response, expected);

        let ttl = paste.grant.as_ref().unwrap().expires - Instant::now();
        assert!(ttl > Duration::from_secs(4));
        assert!(ttl <= Duration::from_secs(5));

        let (primary, response) = begin_fake(true, &[(0, b"x")]);
        let password = grant_password(&primary);
        let mut expected = Vec::new();
        expected.extend_from_slice(PREFIX);
        expected.extend_from_slice(b"OK:loc=primary:pw=");
        expected.extend_from_slice(password.as_bytes());
        expected.extend_from_slice(ST);
        expected.extend_from_slice(&data("", ".", b"text/plain"));
        expected.extend_from_slice(&result("", "DONE"));
        assert_eq!(response, expected);
    }

    #[test]
    fn yazi_round_trips_the_paste_event_password_as_utf8() {
        let (mut paste, response) = begin_fake(false, &[(0, b"hello")]);
        let encoded = packets(&response)[0]
            .split(|&byte| byte == b':')
            .find_map(|field| field.strip_prefix(b"pw="))
            .unwrap();
        let password = String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap();
        assert!(password.bytes().all(|byte| byte.is_ascii_graphic()));
        assert_eq!(STANDARD.decode(&password).unwrap().len(), 18);

        let read = |pw: &str| format!("type=read:pw={pw}:name=UGFzdGUgZXZlbnQ=;dGV4dC9wbGFpbg==");
        assert_eq!(
            feed(&mut paste, read(&password).as_bytes()),
            result("", "EPERM")
        );
        let valid = read(&STANDARD.encode(password));
        assert_eq!(feed(&mut paste, valid.as_bytes()), result("", "OK"));
        let mut expected = data("", "text/plain", b"hello");
        expected.extend_from_slice(&result("", "DONE"));
        assert_eq!(pump_all(&mut paste).1, expected);
        assert_eq!(feed(&mut paste, valid.as_bytes()), result("", "EPERM"));
    }

    #[test]
    fn paste_blocks_following_input_only_until_done_expiry_or_revocation() {
        let (mut paste, _) = begin_fake(false, &[(0, b"text")]);
        assert!(paste.transferring());
        let read = request(&paste, false, "", "text/plain");
        assert_eq!(feed(&mut paste, &read), result("", "OK"));
        assert!(paste.transferring());
        pump_all(&mut paste);
        assert!(!paste.transferring());
        let (mut expired, _) = begin_fake(true, &[(0, b"text")]);
        expired.expire(expired.expires_at().unwrap());
        assert!(!expired.transferring());
        let (mut revoked, _) = begin_fake(false, &[(0, b"text")]);
        revoked.revoke();
        assert!(!revoked.transferring());
        let (empty, _) = begin_fake(false, &[]);
        assert!(!empty.transferring());
    }

    #[test]
    fn damaged_requests_are_ignored_and_ids_are_filtered() {
        let malformed: &[&[u8]] = &[
            b"type=read;***=",
            b"type=read;Lg",
            b"type=read:status=DATA;Lg==",
            b"type=write;aW1hZ2UvcG5n",
            b"type=read:loc=other;Lg==",
            b"type=read;",
            b"type=read:name=***;Lg==",
            b"id=12345678901234567890123456789012345678901234567890123456789012345:type=read;Lg==",
        ];
        for packet in malformed {
            assert!(
                Request::parse(packet).is_none(),
                "{:?}",
                String::from_utf8_lossy(packet)
            );
        }
        let parsed = Request::parse(b"id=3+4!\x07:type=read;aW1hZ2UvcG5nIHRleHQvcGxhaW4=").unwrap();
        assert_eq!(parsed.id.as_bytes(), b"3+4");
        assert_eq!(parsed.wanted, (1 << 0) | (1 << 1));
        assert!(!parsed.list);
        assert!(!parsed.named);
        assert!(parsed.password.is_empty());

        let (mut paste, _) = begin_fake(false, &[(0, b"hello")]);
        let mut out = Vec::new();
        paste.packet(Some(b"type=read:status=DATA;Lg=="), true, true, &mut out);
        assert!(out.is_empty());
        assert!(paste.grant.is_some());

        let packet = request(&paste, false, "3+4!\x07", "text/plain");
        assert_eq!(feed(&mut paste, &packet), result("3+4", "OK"));
    }

    #[test]
    fn data_requires_single_use_password_and_human_name() {
        let (mut paste, _) = begin_fake(false, &[(0, b"hello")]);
        let password = grant_password(&paste);

        let missing_name = format!("type=read:pw={password};{}", STANDARD.encode("text/plain"));
        assert_eq!(
            feed(&mut paste, missing_name.as_bytes()),
            result("", "EPERM")
        );
        assert!(paste.grant.is_some());

        let wrong = format!(
            "type=read:pw=bad:name=UGFzdGUgZXZlbnQ=;{}",
            STANDARD.encode("text/plain")
        );
        assert_eq!(feed(&mut paste, wrong.as_bytes()), result("", "EPERM"));
        assert!(paste.grant.is_some());

        let invalid_name = format!(
            "type=read:pw={password}:name=/w==;{}",
            STANDARD.encode("text/plain")
        );
        assert_eq!(
            feed(&mut paste, invalid_name.as_bytes()),
            result("", "EPERM")
        );
        assert!(paste.grant.is_some());

        let valid = request(&paste, false, "", "text/plain");
        assert_eq!(feed(&mut paste, &valid), result("", "OK"));
        assert!(paste.grant.is_none());
        let (_, sent) = pump_all(&mut paste);
        let mut expected = data("", "text/plain", b"hello");
        expected.extend_from_slice(&result("", "DONE"));
        assert_eq!(sent, expected);
        assert_eq!(paste.snapshot.mask(), 0);
        assert_eq!(paste.expires_at(), None);
        assert_eq!(feed(&mut paste, &valid), result("", "EPERM"));
        assert_eq!(pump_all(&mut paste).1, b"".as_slice());
    }

    #[test]
    fn primary_password_cannot_read_regular_or_survive_expiry() {
        let (mut paste, _) = begin_fake(true, &[(0, b"primary")]);
        let regular = request(&paste, false, "r", "text/plain");
        assert_eq!(feed(&mut paste, &regular), result("r", "EPERM"));
        assert!(paste.grant.is_some());

        let primary = request(&paste, true, "p", "text/plain");
        assert_eq!(feed(&mut paste, &primary), result("p", "OK"));
        let (_, sent) = pump_all(&mut paste);
        assert!(sent.ends_with(&result("p", "DONE")));

        let (mut expired, _) = begin_fake(false, &[(0, b"old")]);
        expired.grant.as_mut().unwrap().expires = Instant::now() - Duration::from_millis(1);
        let packet = request(&expired, false, "", "text/plain");
        assert_eq!(feed(&mut expired, &packet), result("", "EPERM"));
        assert!(expired.grant.is_none());
    }

    #[test]
    fn listing_metadata_needs_no_password_and_respects_primary() {
        let mut paste = Paste::default();
        let mut out = Vec::new();
        paste.packet(Some(b"type=read:id=abc;Lg=="), true, true, &mut out);
        assert_eq!(out, list("abc", ""));
        assert!(!paste.pump(|_| true));

        let (mut paste, _) = begin_fake(true, &[(0, b"text"), (1, &[1, 2])]);
        let mut out = Vec::new();
        paste.packet(Some(b"type=read:id=reg;Lg=="), true, true, &mut out);
        assert_eq!(out, list("reg", ""));

        let mut out = Vec::new();
        paste.packet(
            Some(b"type=read:loc=primary:id=pri;Lg=="),
            true,
            true,
            &mut out,
        );
        assert_eq!(out, list("pri", "text/plain image/png"));
        assert!(paste.grant.is_some());
    }

    #[test]
    fn busy_is_explicit_and_revocation_stops_everything() {
        let data_bytes = vec![7u8; DATA_CHUNK * 6 + 17];
        let (mut paste, _) = begin_fake(false, &[(1, &data_bytes)]);
        let first = request(&paste, false, "a", "image/png");
        let second = request(&paste, false, "b", "image/png");
        assert_eq!(feed(&mut paste, &first), result("a", "OK"));
        assert!(paste.reply.is_some());

        assert_eq!(feed(&mut paste, &second), result("b", "EBUSY"));
        let list_request = b"type=read:id=c;Lg==";
        let mut out = Vec::new();
        paste.packet(Some(list_request), true, true, &mut out);
        assert_eq!(out, result("c", "EBUSY"));

        let mut attempted = Vec::new();
        assert!(paste.pump(|batch| {
            attempted = batch;
            false
        }));
        assert!(!attempted.is_empty());
        assert!(paste.reply.is_some());

        paste.packet(None, true, true, &mut Vec::new());
        assert!(paste.reply.is_none());
        assert!(paste.grant.is_none());
        assert_eq!(paste.snapshot.mask(), 0);
        assert!(!paste.pump(|_| true));

        let (mut paste, _) = begin_fake(false, &[(0, b"text")]);
        let packet = request(&paste, false, "c", "text/plain");
        let mut out = Vec::new();
        paste.packet(Some(&packet), true, false, &mut out);
        assert_eq!(out, result("c", "EPERM"));
        assert!(paste.grant.is_none());
        assert_eq!(paste.snapshot.mask(), 0);
        assert_eq!(feed(&mut paste, &packet), result("c", "EPERM"));
    }

    #[test]
    fn disabled_paste_events_reject_data_but_keep_metadata() {
        let (mut paste, _) = begin_fake(false, &[(0, b"text")]);
        let packet = request(&paste, false, "d", "text/plain");
        let mut out = Vec::new();
        paste.packet(Some(&packet), false, true, &mut out);
        assert_eq!(out, result("d", "EPERM"));
        assert!(paste.grant.is_none());
        assert_eq!(paste.snapshot.mask(), 0);

        let mut out = Vec::new();
        paste.packet(Some(b"type=read:id=l;Lg=="), false, true, &mut out);
        assert_eq!(out, list("l", "text/plain"));
    }

    #[test]
    fn png_shortcut_only_reads_png() {
        assert_eq!(capture_order(true), &[PNG_INDEX]);
        assert_eq!(capture_order(false), &[0, PNG_INDEX, 2, 3, 4]);
        let (mut paste, _) = begin_fake(false, &[(1, &[1, 2])]);
        let packet = request(&paste, false, "", "image/png");
        assert_eq!(feed(&mut paste, &packet), result("", "OK"));
        let (_, sent) = pump_all(&mut paste);
        let mut expected = data("", "image/png", &[1, 2]);
        expected.extend_from_slice(&result("", "DONE"));
        assert_eq!(sent, expected);
    }

    #[test]
    fn expiry_releases_data_without_interrupting_an_authorized_reply() {
        let (mut paste, _) = begin_fake(false, &[(0, b"text"), (1, &[1, 2])]);
        let expires = paste.expires_at().unwrap();
        assert!(expires > Instant::now());
        paste.expire(expires + Duration::from_millis(1));
        assert!(paste.grant.is_none());
        assert_eq!(paste.expires_at(), None);
        assert_eq!(paste.snapshot.mask(), 0);

        let mut list_out = Vec::new();
        paste.packet(Some(b"type=read:id=exp;Lg=="), true, true, &mut list_out);
        assert_eq!(list_out, list("exp", "text/plain image/png"));

        let (mut expired, _) = begin_fake(false, &[(1, &[3, 4])]);
        expired.grant.as_mut().unwrap().expires = Instant::now() - Duration::from_millis(1);
        let mut out = Vec::new();
        expired.packet(Some(b"type=read:id=late;Lg=="), true, true, &mut out);
        assert_eq!(out, list("late", "image/png"));
        assert_eq!(expired.snapshot.mask(), 0);
        assert!(expired.grant.is_none());

        let image: Vec<u8> = (0..(DATA_CHUNK * 6 + 9))
            .map(|index| (index % 239) as u8)
            .collect();
        let (mut active, _) = begin_fake(false, &[(1, &image)]);
        let packet = request(&active, false, "run", "image/png");
        assert_eq!(feed(&mut active, &packet), result("run", "OK"));
        assert!(active.pump(|_| true));
        active.expire(Instant::now() + Duration::from_secs(60));
        assert!(active.reply.is_some());
        let (_, sent) = pump_all(&mut active);
        assert!(sent.ends_with(&result("run", "DONE")));
        assert_eq!(active.snapshot.mask(), 0);
    }

    #[test]
    fn requested_types_are_served_in_canonical_order_with_chunks() {
        let image: Vec<u8> = (0..(DATA_CHUNK * 6 + 17))
            .map(|index| (index % 251) as u8)
            .collect();
        let (mut paste, _) = begin_fake(false, &[(0, b"hello"), (4, &[9, 8]), (1, &image)]);
        let packet = request(&paste, false, "z", "text/plain image/gif image/png");
        assert_eq!(feed(&mut paste, &packet), result("z", "OK"));

        let (batches, all) = pump_all(&mut paste);
        assert!(batches.len() >= 2);
        assert!(batches.iter().all(|batch| batch.len() <= 64 * 1024));
        assert!(batches[0].len() >= BATCH_TARGET);

        let packets = packets(&all);
        let mut index = 0;
        let mut decoded = Vec::new();
        for (mime, expected) in [
            ("text/plain", b"hello".as_slice()),
            ("image/png", image.as_slice()),
            ("image/gif", &[9u8, 8][..]),
        ] {
            let header = format!(
                "\x1b]5522;type=read:status=DATA:mime={}:id=z;",
                STANDARD.encode(mime.as_bytes())
            );
            while decoded.len() < expected.len() {
                let packet = packets[index];
                index += 1;
                assert!(
                    packet.starts_with(header.as_bytes()),
                    "{:?}",
                    String::from_utf8_lossy(packet)
                );
                let chunk = STANDARD.decode(&packet[header.len()..]).unwrap();
                assert!(!chunk.is_empty());
                assert!(chunk.len() <= DATA_CHUNK);
                decoded.extend_from_slice(&chunk);
            }
            assert_eq!(decoded, expected);
            decoded.clear();
        }
        assert_eq!(with_st(packets[index]), result("z", "DONE"));
        assert_eq!(packets.len(), index + 1);
        assert_eq!(paste.snapshot.mask(), 0);
        assert_eq!(paste.expires_at(), None);
    }

    #[test]
    fn unavailable_types_complete_without_data_and_consume_the_grant() {
        let (mut paste, _) = begin_fake(false, &[(0, b"text")]);
        let packet = request(&paste, false, "u", "image/webp");
        let mut expected = result("u", "OK");
        expected.extend_from_slice(&result("u", "DONE"));
        assert_eq!(feed(&mut paste, &packet), expected);
        assert!(paste.reply.is_none());
        assert!(paste.grant.is_none());
        assert_eq!(pump_all(&mut paste).1, b"".as_slice());
    }

    #[test]
    fn pump_retains_unsent_batches_and_completes_once() {
        let image: Vec<u8> = (0..(DATA_CHUNK * 6 + 100))
            .map(|index| (index % 253) as u8)
            .collect();
        let (mut paste, _) = begin_fake(false, &[(1, &image)]);
        let packet = request(&paste, false, "pb", "image/png");
        assert_eq!(feed(&mut paste, &packet), result("pb", "OK"));

        let mut attempted = Vec::new();
        assert!(paste.pump(|batch| {
            attempted = batch;
            false
        }));
        assert!(!attempted.is_empty());
        let reply = paste.reply.as_ref().unwrap();
        assert_eq!(reply.remaining, 1 << PNG_INDEX);
        assert_eq!(reply.offset, 0);

        let mut accepted = Vec::new();
        assert!(paste.pump(|batch| {
            accepted.extend_from_slice(&batch);
            true
        }));
        assert_eq!(paste.reply.as_ref().unwrap().offset, DATA_CHUNK * 6);

        let mut rejected = Vec::new();
        assert!(paste.pump(|batch| {
            rejected = batch;
            false
        }));
        assert!(!rejected.is_empty());
        assert!(paste.reply.is_some());

        assert!(!paste.pump(|batch| {
            accepted.extend_from_slice(&batch);
            true
        }));
        assert!(paste.reply.is_none());

        let packets = packets(&accepted);
        let header = format!(
            "\x1b]5522;type=read:status=DATA:mime={}:id=pb;",
            STANDARD.encode(b"image/png")
        );
        let mut decoded = Vec::new();
        for packet in &packets[..packets.len() - 1] {
            assert!(packet.starts_with(header.as_bytes()));
            decoded.extend_from_slice(&STANDARD.decode(&packet[header.len()..]).unwrap());
        }
        assert_eq!(decoded, image);
        assert_eq!(with_st(packets[packets.len() - 1]), result("pb", "DONE"));
        assert_eq!(paste.snapshot.mask(), 0);
        assert_eq!(paste.expires_at(), None);

        let (mut small, _) = begin_fake(false, &[(0, b"hi")]);
        let packet = request(&small, false, "s", "text/plain");
        assert_eq!(feed(&mut small, &packet), result("s", "OK"));
        assert!(small.pump(|_| false));
        assert!(small.reply.is_some());
        let mut accepted = Vec::new();
        assert!(!small.pump(|batch| {
            accepted.extend_from_slice(&batch);
            true
        }));
        let mut expected = data("s", "text/plain", b"hi");
        expected.extend_from_slice(&result("s", "DONE"));
        assert_eq!(accepted, expected);
    }

    #[test]
    fn pipe_reader_timeout_and_limit_are_bounded() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::thread;

        assert_eq!(MAX_DATA_BYTES, 8 * 1024 * 1024);
        assert_eq!(DATA_CHUNK, 4095);
        assert!(CAPTURE_UI_TIMEOUT > CAPTURE_TIMEOUT);

        let (_writer, reader) = UnixStream::pair().unwrap();
        let start = Instant::now();
        assert!(read_limited(reader, Instant::now() + Duration::from_millis(30), 1024).is_none());
        assert!(start.elapsed() < Duration::from_secs(1));

        let (mut writer, reader) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let _ = writer.write_all(&[7u8; 64]);
        });
        assert!(read_limited(reader, Instant::now() + Duration::from_secs(1), 32).is_none());
        handle.join().unwrap();

        let (mut writer, reader) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            writer.write_all(&[9u8; 32]).unwrap();
        });
        assert_eq!(
            read_limited(reader, Instant::now() + Duration::from_secs(1), 32).unwrap(),
            vec![9u8; 32]
        );
        handle.join().unwrap();
    }
}
