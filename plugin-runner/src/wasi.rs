//! The WASI 0.2 imports a sync plugin makes, served from memory.
//!
//! A plugin is promised little: read-only directories it was told about, a
//! stdout and stderr that are captured a line at a time, a clock, and some
//! randomness. There are no sockets, no writable files and no environment.
//! `wasmtime-wasi` provides all of that on a host; it does not build for a
//! canister, so the same surface is written out here against a snapshot of
//! the directories taken before the plugin starts.
//!
//! Interfaces are matched by name without their version, so a plugin built
//! against any 0.2.x is served by the same functions.

use std::collections::BTreeMap;
use std::sync::Arc;

use icp_events::{OutputStream, StepReporter};

use crate::abi::Val;
use crate::component::Error;

/// A file tree held in memory.
pub enum Node {
    Dir(BTreeMap<String, Arc<Node>>),
    File(Vec<u8>),
}

impl Node {
    fn kind(&self) -> Val {
        Val::enum_(match self {
            Node::Dir(_) => "directory",
            Node::File(_) => "regular-file",
        })
    }

    fn size(&self) -> u64 {
        match self {
            Node::Dir(_) => 0,
            Node::File(bytes) => bytes.len() as u64,
        }
    }
}

/// The most a plugin may write to one of its output streams; the rest is
/// dropped and counted. The limit icp-cli's own runtime applies.
const MAX_PLUGIN_OUTPUT: usize = 1024 * 1024;

/// Collects a plugin's output into lines and reports each as it completes.
struct Capture {
    label: &'static str,
    stream: OutputStream,
    partial: Vec<u8>,
    written: usize,
    dropped: usize,
}

impl Capture {
    fn new(label: &'static str, stream: OutputStream) -> Self {
        Self { label, stream, partial: Vec::new(), written: 0, dropped: 0 }
    }
}

/// Drop ANSI escape sequences: a plugin's colours mean nothing in a log.
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // A CSI sequence runs to its final byte; any other escape is two characters.
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

enum Resource {
    Descriptor(Arc<Node>),
    /// A file being read through a stream.
    Input { file: Arc<Node>, position: usize },
    /// Stdin: always at its end.
    EmptyInput,
    Stdout,
    Stderr,
    Entries { entries: Vec<(String, Val)>, position: usize },
    Pollable,
}

pub struct Wasi {
    /// Every resource the guest holds a handle to. One table for all types:
    /// the handle is the index.
    table: Vec<Option<Resource>>,
    preopens: Vec<(String, Arc<Node>)>,
    reporter: StepReporter,
    stdout: Capture,
    stderr: Capture,
    /// Lines of stderr, kept for the caller to show once the plugin is done.
    pub retained: Vec<String>,
    /// Nanoseconds since the Unix epoch.
    now: u64,
    random: u64,
}

fn code(name: &str) -> Val {
    Val::err(Val::enum_(name))
}

fn arg(args: &[Val], index: usize) -> Result<&Val, Error> {
    args.get(index).ok_or_else(|| Error::Trap(format!("missing argument {index}")))
}

fn datetime(nanos: u64) -> Val {
    Val::record([
        ("seconds", Val::U64(nanos / 1_000_000_000)),
        ("nanoseconds", Val::U32((nanos % 1_000_000_000) as u32)),
    ])
}

fn stat(node: &Node) -> Val {
    // The bundle's files carry no times worth reporting; the epoch is what a
    // reproducible archive records anyway.
    let epoch = || Val::some(datetime(0));
    Val::record([
        ("type", node.kind()),
        ("link-count", Val::U64(1)),
        ("size", Val::U64(node.size())),
        ("data-access-timestamp", epoch()),
        ("data-modification-timestamp", epoch()),
        ("status-change-timestamp", epoch()),
    ])
}

/// Walk `path` down from `start`. A path may not leave the directory it is
/// resolved against, which is the whole of the sandbox.
fn walk(start: &Arc<Node>, path: &str) -> Result<Arc<Node>, &'static str> {
    if path.starts_with('/') {
        return Err("not-permitted");
    }
    let mut stack = vec![start.clone()];
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if stack.len() == 1 {
                    return Err("not-permitted");
                }
                stack.pop();
            }
            name => {
                let next = match &**stack.last().expect("never empty") {
                    Node::Dir(children) => children.get(name).cloned().ok_or("no-entry")?,
                    Node::File(_) => return Err("not-directory"),
                };
                stack.push(next);
            }
        }
    }
    Ok(stack.pop().expect("never empty"))
}

impl Wasi {
    pub fn new(preopens: Vec<(String, Arc<Node>)>, reporter: StepReporter, now: u64) -> Self {
        Self {
            table: Vec::new(),
            preopens,
            reporter,
            stdout: Capture::new("stdout", OutputStream::Stdout),
            stderr: Capture::new("stderr", OutputStream::Stderr),
            retained: Vec::new(),
            now,
            // Seeded from the clock, which is all a canister has without an
            // inter-canister call. Nothing a sync plugin is given is secret.
            random: now | 1,
        }
    }

    pub fn set_now(&mut self, now: u64) {
        self.now = now;
    }

    fn insert(&mut self, resource: Resource) -> Val {
        let index = match self.table.iter().position(Option::is_none) {
            Some(free) => {
                self.table[free] = Some(resource);
                free
            }
            None => {
                self.table.push(Some(resource));
                self.table.len() - 1
            }
        };
        Val::Handle(index as u32)
    }

    pub fn drop_resource(&mut self, handle: u32) {
        if let Some(slot) = self.table.get_mut(handle as usize) {
            *slot = None;
        }
    }

    fn get(&mut self, handle: &Val) -> Result<&mut Resource, Error> {
        let index = handle.as_u32()?;
        self.table
            .get_mut(index as usize)
            .and_then(Option::as_mut)
            .ok_or_else(|| Error::Trap(format!("unknown resource handle {index}")))
    }

    fn descriptor(&mut self, handle: &Val) -> Result<Arc<Node>, Error> {
        match self.get(handle)? {
            Resource::Descriptor(node) => Ok(node.clone()),
            _ => Err(Error::Trap("handle is not a descriptor".to_owned())),
        }
    }

    fn next_random(&mut self) -> u64 {
        // xorshift64*
        self.random ^= self.random >> 12;
        self.random ^= self.random << 25;
        self.random ^= self.random >> 27;
        self.random.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn random_bytes(&mut self, len: u64) -> Val {
        let mut bytes = Vec::with_capacity(len as usize);
        while (bytes.len() as u64) < len {
            let word = self.next_random().to_le_bytes();
            let take = (len as usize - bytes.len()).min(8);
            bytes.extend_from_slice(&word[..take]);
        }
        Val::Bytes(bytes)
    }

    fn emit(&mut self, stderr: bool, line: String) {
        let stream = if stderr { self.stderr.stream } else { self.stdout.stream };
        self.reporter.output(stream, line.clone());
        if stderr {
            self.retained.push(line);
        }
    }

    fn write(&mut self, stderr: bool, bytes: &[u8]) {
        let capture = if stderr { &mut self.stderr } else { &mut self.stdout };
        let room = MAX_PLUGIN_OUTPUT.saturating_sub(capture.written);
        let accepted = &bytes[..bytes.len().min(room)];
        capture.written += accepted.len();
        capture.dropped += bytes.len() - accepted.len();
        capture.partial.extend_from_slice(accepted);
        let mut lines = Vec::new();
        while let Some(end) = capture.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = capture.partial.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            lines.push(strip_ansi(line.trim_end_matches('\n').trim_end_matches('\r')));
        }
        for line in lines {
            self.emit(stderr, line);
        }
    }

    /// Report what is left of an unfinished line, and anything dropped.
    pub fn finish(&mut self) {
        for stderr in [false, true] {
            let capture = if stderr { &mut self.stderr } else { &mut self.stdout };
            let partial = std::mem::take(&mut capture.partial);
            let (dropped, label) = (capture.dropped, capture.label);
            let line = String::from_utf8_lossy(&partial);
            let line = line.trim_end_matches('\n').trim_end_matches('\r');
            if !line.is_empty() {
                self.emit(stderr, strip_ansi(line));
            }
            if dropped > 0 {
                self.emit(stderr, format!("… {dropped} bytes of {label} truncated"));
            }
        }
    }

    fn read_stream(&mut self, handle: &Val, len: u64) -> Result<Val, Error> {
        let closed = || Val::err(Val::Variant("closed".to_owned(), None));
        Ok(match self.get(handle)? {
            Resource::Input { file, position } => {
                let Node::File(bytes) = &**file else {
                    return Ok(closed());
                };
                if *position >= bytes.len() {
                    return Ok(closed());
                }
                let end = bytes.len().min(position.saturating_add(len.min(usize::MAX as u64) as usize));
                let chunk = bytes[*position..end].to_vec();
                *position = end;
                Val::ok(Val::Bytes(chunk))
            }
            Resource::EmptyInput => closed(),
            _ => return Err(Error::Trap("handle is not an input stream".to_owned())),
        })
    }

    fn write_stream(&mut self, handle: &Val, bytes: &[u8]) -> Result<Val, Error> {
        let stderr = match self.get(handle)? {
            Resource::Stdout => false,
            Resource::Stderr => true,
            _ => return Err(Error::Trap("handle is not an output stream".to_owned())),
        };
        self.write(stderr, bytes);
        Ok(Val::ok_unit())
    }

    fn open_at(&mut self, args: &[Val]) -> Result<Val, Error> {
        let dir = self.descriptor(arg(args, 0)?)?;
        let path = arg(args, 2)?.as_str()?;
        let (open_flags, flags) = (arg(args, 3)?, arg(args, 4)?);
        if ["create", "truncate", "exclusive"].iter().any(|f| open_flags.has_flag(f))
            || flags.has_flag("write")
            || flags.has_flag("mutate-directory")
        {
            return Ok(code("read-only"));
        }
        let node = match walk(&dir, path) {
            Ok(node) => node,
            Err(error) => return Ok(code(error)),
        };
        if open_flags.has_flag("directory") && matches!(*node, Node::File(_)) {
            return Ok(code("not-directory"));
        }
        Ok(Val::ok(self.insert(Resource::Descriptor(node))))
    }

    fn metadata_hash(node: &Arc<Node>) -> Val {
        // What the guest wants from this is to tell two files apart, and a
        // node in a tree that never changes is identified by where it lives.
        Val::ok(Val::record([
            ("lower", Val::U64(Arc::as_ptr(node) as usize as u64)),
            ("upper", Val::U64(node.size())),
        ]))
    }

    /// Serve one import. `interface` is the import's name with any version
    /// removed.
    pub fn call(&mut self, interface: &str, name: &str, args: &[Val]) -> Result<Option<Val>, Error> {
        let value = match (interface, name) {
            ("wasi:cli/environment", "get-environment" | "get-arguments") => Val::List(Vec::new()),
            ("wasi:cli/environment", "initial-cwd") => Val::none(),
            ("wasi:cli/exit", "exit") => {
                let success = matches!(arg(args, 0)?, Val::Result(Ok(_)));
                return Err(Error::Exit { success });
            }
            ("wasi:cli/exit", "exit-with-code") => {
                return Err(Error::Exit { success: arg(args, 0)?.as_u32()? == 0 });
            }
            ("wasi:cli/stdin", "get-stdin") => self.insert(Resource::EmptyInput),
            ("wasi:cli/stdout", "get-stdout") => self.insert(Resource::Stdout),
            ("wasi:cli/stderr", "get-stderr") => self.insert(Resource::Stderr),
            // Nothing a plugin writes to is a terminal.
            (
                "wasi:cli/terminal-stdin" | "wasi:cli/terminal-stdout" | "wasi:cli/terminal-stderr",
                "get-terminal-stdin" | "get-terminal-stdout" | "get-terminal-stderr",
            ) => Val::none(),

            // Nothing here ever blocks, so everything is always ready.
            ("wasi:io/poll", "[method]pollable.block") => return Ok(None),
            ("wasi:io/poll", "[method]pollable.ready") => Val::Bool(true),
            ("wasi:io/poll", "poll") => {
                Val::List((0..arg(args, 0)?.as_list()?.len() as u32).map(Val::U32).collect())
            }
            ("wasi:io/error", "[method]error.to-debug-string") => Val::string("stream error"),

            ("wasi:io/streams", "[method]input-stream.read" | "[method]input-stream.blocking-read") => {
                self.read_stream(arg(args, 0)?, arg(args, 1)?.as_u64()?)?
            }
            ("wasi:io/streams", "[method]input-stream.subscribe" | "[method]output-stream.subscribe") => {
                self.insert(Resource::Pollable)
            }
            ("wasi:io/streams", "[method]output-stream.check-write") => Val::ok(Val::U64(1 << 16)),
            (
                "wasi:io/streams",
                "[method]output-stream.write" | "[method]output-stream.blocking-write-and-flush",
            ) => self.write_stream(arg(args, 0)?, arg(args, 1)?.as_bytes()?)?,
            ("wasi:io/streams", "[method]output-stream.flush" | "[method]output-stream.blocking-flush") => {
                Val::ok_unit()
            }

            ("wasi:clocks/wall-clock", "now") => datetime(self.now),
            ("wasi:clocks/wall-clock", "resolution") => datetime(1),
            ("wasi:clocks/monotonic-clock", "now") => Val::U64(self.now),
            ("wasi:clocks/monotonic-clock", "resolution") => Val::U64(1),
            ("wasi:clocks/monotonic-clock", "subscribe-instant" | "subscribe-duration") => {
                self.insert(Resource::Pollable)
            }

            ("wasi:random/random" | "wasi:random/insecure", "get-random-bytes" | "get-insecure-random-bytes") => {
                self.random_bytes(arg(args, 0)?.as_u64()?)
            }
            ("wasi:random/random" | "wasi:random/insecure", "get-random-u64" | "get-insecure-random-u64") => {
                Val::U64(self.next_random())
            }
            ("wasi:random/insecure-seed", "insecure-seed") => {
                Val::Tuple(vec![Val::U64(self.next_random()), Val::U64(self.next_random())])
            }

            ("wasi:filesystem/preopens", "get-directories") => {
                let preopens = self.preopens.clone();
                Val::List(
                    preopens
                        .into_iter()
                        .map(|(path, node)| Val::Tuple(vec![self.insert(Resource::Descriptor(node)), Val::String(path)]))
                        .collect(),
                )
            }
            ("wasi:filesystem/types", "filesystem-error-code") => Val::none(),
            ("wasi:filesystem/types", "[method]descriptor.get-type") => {
                Val::ok(self.descriptor(arg(args, 0)?)?.kind())
            }
            ("wasi:filesystem/types", "[method]descriptor.get-flags") => {
                self.descriptor(arg(args, 0)?)?;
                Val::ok(Val::Flags(vec!["read".to_owned()]))
            }
            ("wasi:filesystem/types", "[method]descriptor.stat") => {
                Val::ok(stat(&*self.descriptor(arg(args, 0)?)?))
            }
            ("wasi:filesystem/types", "[method]descriptor.stat-at") => {
                let dir = self.descriptor(arg(args, 0)?)?;
                match walk(&dir, arg(args, 2)?.as_str()?) {
                    Ok(node) => Val::ok(stat(&node)),
                    Err(error) => code(error),
                }
            }
            ("wasi:filesystem/types", "[method]descriptor.metadata-hash") => {
                Self::metadata_hash(&self.descriptor(arg(args, 0)?)?)
            }
            ("wasi:filesystem/types", "[method]descriptor.metadata-hash-at") => {
                let dir = self.descriptor(arg(args, 0)?)?;
                match walk(&dir, arg(args, 2)?.as_str()?) {
                    Ok(node) => Self::metadata_hash(&node),
                    Err(error) => code(error),
                }
            }
            ("wasi:filesystem/types", "[method]descriptor.is-same-object") => {
                let (a, b) = (self.descriptor(arg(args, 0)?)?, self.descriptor(arg(args, 1)?)?);
                Val::Bool(Arc::ptr_eq(&a, &b))
            }
            ("wasi:filesystem/types", "[method]descriptor.open-at") => self.open_at(args)?,
            ("wasi:filesystem/types", "[method]descriptor.read-via-stream") => {
                let file = self.descriptor(arg(args, 0)?)?;
                let position = arg(args, 1)?.as_u64()?.min(usize::MAX as u64) as usize;
                match *file {
                    Node::Dir(_) => code("is-directory"),
                    Node::File(_) => Val::ok(self.insert(Resource::Input { file, position })),
                }
            }
            ("wasi:filesystem/types", "[method]descriptor.read") => {
                let file = self.descriptor(arg(args, 0)?)?;
                let (len, offset) = (arg(args, 1)?.as_u64()?, arg(args, 2)?.as_u64()?);
                match &*file {
                    Node::Dir(_) => code("is-directory"),
                    Node::File(bytes) => {
                        let start = bytes.len().min(offset.min(usize::MAX as u64) as usize);
                        let end = bytes.len().min(start.saturating_add(len.min(usize::MAX as u64) as usize));
                        Val::ok(Val::Tuple(vec![Val::Bytes(bytes[start..end].to_vec()), Val::Bool(end == bytes.len())]))
                    }
                }
            }
            ("wasi:filesystem/types", "[method]descriptor.read-directory") => {
                let dir = self.descriptor(arg(args, 0)?)?;
                match &*dir {
                    Node::File(_) => code("not-directory"),
                    Node::Dir(children) => {
                        let entries = children.iter().map(|(name, node)| (name.clone(), node.kind())).collect();
                        Val::ok(self.insert(Resource::Entries { entries, position: 0 }))
                    }
                }
            }
            ("wasi:filesystem/types", "[method]directory-entry-stream.read-directory-entry") => {
                match self.get(arg(args, 0)?)? {
                    Resource::Entries { entries, position } => match entries.get(*position) {
                        Some((name, kind)) => {
                            *position += 1;
                            Val::ok(Val::some(Val::record([("type", kind.clone()), ("name", Val::string(name.clone()))])))
                        }
                        None => Val::ok(Val::none()),
                    },
                    _ => return Err(Error::Trap("handle is not a directory stream".to_owned())),
                }
            }
            ("wasi:filesystem/types", "[method]descriptor.sync" | "[method]descriptor.sync-data") => Val::ok_unit(),
            // Everything else on a descriptor changes the filesystem.
            ("wasi:filesystem/types", _) => code("read-only"),

            _ => {
                return Err(Error::Trap(format!(
                    "the plugin called {interface}#{name}, which this runtime does not provide"
                )));
            }
        };
        Ok(Some(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Arc<Node> {
        let file = |s: &str| Arc::new(Node::File(s.as_bytes().to_vec()));
        let sub = Arc::new(Node::Dir(BTreeMap::from([("b.txt".to_owned(), file("bee"))])));
        Arc::new(Node::Dir(BTreeMap::from([("a.txt".to_owned(), file("ay")), ("sub".to_owned(), sub)])))
    }

    #[test]
    fn a_path_cannot_leave_the_directory_it_is_resolved_against() {
        let root = tree();
        assert!(walk(&root, "sub/b.txt").is_ok());
        assert!(walk(&root, "sub/../a.txt").is_ok());
        assert_eq!(walk(&root, "..").err(), Some("not-permitted"));
        assert_eq!(walk(&root, "sub/../../a.txt").err(), Some("not-permitted"));
        assert_eq!(walk(&root, "/a.txt").err(), Some("not-permitted"));
        assert_eq!(walk(&root, "nope").err(), Some("no-entry"));
        assert_eq!(walk(&root, "a.txt/x").err(), Some("not-directory"));
    }

    #[test]
    fn a_file_is_read_through_a_stream_to_its_end() {
        let mut wasi = Wasi::new(vec![("d".to_owned(), tree())], StepReporter::null(), 0);
        let Some(Val::List(dirs)) = wasi.call("wasi:filesystem/preopens", "get-directories", &[]).unwrap() else {
            panic!("no preopens")
        };
        let Val::Tuple(first) = &dirs[0] else { panic!("not a tuple") };
        let open = [first[0].clone(), Val::Flags(vec![]), Val::string("sub/b.txt"), Val::Flags(vec![]), Val::Flags(vec!["read".into()])];
        let Some(Val::Result(Ok(Some(file)))) = wasi.call("wasi:filesystem/types", "[method]descriptor.open-at", &open).unwrap() else {
            panic!("open failed")
        };
        let Some(Val::Result(Ok(Some(stream)))) =
            wasi.call("wasi:filesystem/types", "[method]descriptor.read-via-stream", &[*file, Val::U64(1)]).unwrap()
        else {
            panic!("no stream")
        };
        let read = [*stream, Val::U64(100)];
        assert_eq!(wasi.call("wasi:io/streams", "[method]input-stream.read", &read).unwrap(), Some(Val::ok(Val::Bytes(b"ee".to_vec()))));
        assert!(matches!(wasi.call("wasi:io/streams", "[method]input-stream.read", &read).unwrap(), Some(Val::Result(Err(_)))));
    }

    #[test]
    fn writes_are_refused_and_output_is_captured_by_line() {
        let mut wasi = Wasi::new(vec![("d".to_owned(), tree())], StepReporter::null(), 0);
        let dir = wasi.insert(Resource::Descriptor(tree()));
        let create = [dir, Val::Flags(vec![]), Val::string("new"), Val::Flags(vec!["create".into()]), Val::Flags(vec![])];
        assert_eq!(wasi.call("wasi:filesystem/types", "[method]descriptor.open-at", &create).unwrap(), Some(code("read-only")));

        let err = wasi.call("wasi:cli/stderr", "get-stderr", &[]).unwrap().unwrap();
        wasi.call("wasi:io/streams", "[method]output-stream.write", &[err.clone(), Val::Bytes(b"one\n\x1b[31mtw".to_vec())]).unwrap();
        wasi.call("wasi:io/streams", "[method]output-stream.write", &[err, Val::Bytes(b"o\x1b[0m".to_vec())]).unwrap();
        wasi.finish();
        assert_eq!(wasi.retained, vec!["one", "two"]);
    }
}
