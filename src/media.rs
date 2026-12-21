//! The tools for files the model can't read as text: images and PDFs.
//!
//! - `open_image` attaches an image from the project folder to the turn,
//!   simplified first: made a small JPEG, as few pixels as still read well,
//!   since every pixel is tokens to the vision model. That's also how one
//!   the agent doesn't take as it is (HEIC from a phone, WebP, TIFF...) is
//!   opened. It's done with what the system has: `sips` on macOS,
//!   ImageMagick, libheif or ffmpeg where installed, Windows' own codecs
//!   through PowerShell. The model can't see an image itself: attached, the
//!   agent's `image_read` tool has a vision model read it.
//! - `read_pdf` returns a PDF's text by page, read with `pdftotext`, MuPDF,
//!   or PDFKit on macOS. With none of those the PDF is attached to the turn,
//!   and the agent's own parser reads it.
//! - `write_pdf` makes a PDF of markdown or HTML, printed by a browser
//!   already there (Chrome, Chromium, Edge, Brave), wkhtmltopdf, WeasyPrint,
//!   pandoc or LibreOffice.
//!
//! Like `explore`, they're run at once with no question asked: the first
//! two only read, and the third writes one file inside the project folder,
//! as a reply's own files are written. Paths stay in that folder.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::files::on_path;

pub const IMAGE_TOOL: &str = "open_image";
pub const PDF_READ_TOOL: &str = "read_pdf";
pub const PDF_WRITE_TOOL: &str = "write_pdf";

/// The agent's own tool, which reads the images attached to a turn.
const IMAGE_READ: &str = "image_read";

/// The longest a converter runs: a browser printing a long document takes
/// its time, a hung one doesn't hold the chat for ever.
const LIMIT: Duration = Duration::from_secs(60);

/// The longer side of an image made for the agent, in pixels. A vision
/// model's tokens go by the pixels: at this a whole image is about a
/// thousand of them, and a screenshot's text still reads.
const LONGEST_SIDE: &str = "1024";
const LONGEST: u32 = 1024;

/// The JPEG quality of an image made for the agent.
const QUALITY: &str = "80";

/// What `explore` says of a file that isn't text, when one of these tools
/// reads it.
pub fn tool_for(path: &Path) -> Option<&'static str> {
    match extension(path).as_str() {
        "pdf" => Some(PDF_READ_TOOL),
        ext if IMAGES.contains(&ext) => Some(IMAGE_TOOL),
        _ => None,
    }
}

/// Whether `name` is one of these tools.
pub fn is_tool(name: &str) -> bool {
    [IMAGE_TOOL, PDF_READ_TOOL, PDF_WRITE_TOOL].contains(&name)
}

/// The tools as offered to the model.
pub fn tools() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": IMAGE_TOOL,
                "description": format!("Open an image file of the project to look at it: PNG, JPEG, HEIC/HEIF, AVIF, WebP, TIFF, GIF or BMP. It's attached to this message, made a small JPEG first to cost fewer tokens. You can't see an image yourself: once it's attached, call `{}` with what you need from it. Don't read an image with `{}` or the shell.", IMAGE_READ, crate::files::EXPLORE_TOOL),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "The image file, relative to the project folder, as `photos/IMG_0001.HEIC`."},
                    },
                    "required": ["path"],
                },
            },
        }),
        json!({
            "type": "function",
            "function": {
                "name": PDF_READ_TOOL,
                "description": format!("Read the text of a PDF file of the project, page by page. A long one comes as far as fits: ask for the rest with `pages`. Don't read a PDF with `{}` or the shell.", crate::files::EXPLORE_TOOL),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "The PDF file, relative to the project folder, as `docs/spec.pdf`."},
                        "pages": {"type": "string", "description": "The pages to read, as `3` or `3-7`. Leave out to read from the first."},
                    },
                    "required": ["path"],
                },
            },
        }),
        json!({
            "type": "function",
            "function": {
                "name": PDF_WRITE_TOOL,
                "description": "Make a PDF file in the project from markdown or HTML: headings, lists, tables, code and images are laid out as a browser prints them. Give the text as `content`, or name a markdown, text or HTML file already in the project as `source`. A PDF can't be written in your reply as other files are: this is how to make one.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "The PDF to write, relative to the project folder, as `docs/report.pdf`. One already there is replaced."},
                        "content": {"type": "string", "description": "The document, as markdown or as a whole HTML page."},
                        "source": {"type": "string", "description": "In place of `content`: a `.md`, `.txt` or `.html` file of the project to make the PDF of."},
                        "title": {"type": "string", "description": "The document's title, when its text has no heading to take it from."},
                    },
                    "required": ["path"],
                },
            },
        }),
    ]
}

/// What a call came to.
#[derive(Debug, Default)]
pub struct Done {
    /// What goes back to the agent.
    pub result: String,
    /// A line for the reply on what was done.
    pub note: String,
    /// A file to attach to the turn before its next round.
    pub attach: Option<PathBuf>,
}

impl Done {
    fn failed(why: String, note: String) -> Self {
        Done { result: format!("Error: {}", why), note, attach: None }
    }
}

/// The file among those `dropped` on the turn's prompt that `asked` names:
/// by its name alone, as the message gives it, or by its full path.
pub fn dropped_named<'a>(dropped: &'a [PathBuf], asked: &str) -> Option<&'a Path> {
    let asked = asked.trim().trim_start_matches("./");
    dropped
        .iter()
        .map(PathBuf::as_path)
        .find(|file| !asked.is_empty() && (Path::new(asked) == *file || file.file_name().is_some_and(|name| name == asked)))
}

/// Run the call of `name` with `arguments` in the project at `root`;
/// `budget` is the characters of text one call returns. A file `dropped`
/// on the turn's prompt is opened or read by its name, where it is, though
/// it's outside the folder: the user gave it.
pub fn run(name: &str, root: &Path, arguments: &str, budget: usize, dropped: &[PathBuf]) -> Done {
    let arguments: Value = match arguments.trim() {
        "" => json!({}),
        text => match serde_json::from_str(text) {
            Ok(value) => value,
            Err(e) => return Done::failed(format!("the arguments aren't valid JSON ({})", e), format!("`{}` called with arguments that don't read", name)),
        },
    };
    // The path, by the names a model gives it.
    let asked = ["path", "file", "paths", "file_path"]
        .iter()
        .find_map(|key| match &arguments[*key] {
            Value::String(path) => Some(path.trim().to_string()),
            Value::Array(list) => list.first().and_then(Value::as_str).map(|p| p.trim().to_string()),
            _ => None,
        })
        .filter(|p| !p.is_empty());
    let Some(asked) = asked else {
        return Done::failed("no `path` given; give {\"path\": \"...\"}, a file of the project".to_string(), format!("`{}` called with no path", name));
    };
    // A file of the project by that name comes first.
    let given = dropped_named(dropped, &asked)
        .filter(|_| name != PDF_WRITE_TOOL && !inside(root, &asked).is_ok_and(|(_, full)| full.exists()));
    let (path, full) = match given {
        Some(file) => (file.file_name().map_or_else(|| asked.clone(), |n| n.to_string_lossy().into_owned()), file.to_path_buf()),
        None => match inside(root, &asked) {
            Ok(found) => found,
            Err(why) => return Done::failed(format!("`{}`: {}", asked, why), format!("Couldn't open {}", asked)),
        },
    };
    match name {
        IMAGE_TOOL => open_image(&path, &full),
        PDF_READ_TOOL => read_pdf(&path, &full, arguments["pages"].as_str(), budget),
        _ => write_pdf(root, &path, &full, &arguments),
    }
}

/// `asked` as a path relative to `root` and in full: inside the folder,
/// by no `..` and no link out of it.
fn inside(root: &Path, asked: &str) -> Result<(String, PathBuf), String> {
    let asked = asked.trim().trim_start_matches("./");
    let relative = crate::files::within(root, asked);
    let path = relative.as_deref().unwrap_or(asked).trim_end_matches('/');
    let safe = !path.is_empty() && Path::new(path).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !safe {
        return Err("give a path relative to the project folder, inside it".to_string());
    }
    let full = root.join(path);
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    // A file not there yet is placed by the folder it goes in.
    let placed = full.canonicalize().ok().or_else(|| {
        let parent = full.parent()?;
        let mut there = parent;
        while !there.exists() {
            there = there.parent()?;
        }
        there.canonicalize().ok()
    });
    if placed.is_some_and(|real| !real.starts_with(&real_root)) {
        return Err("it leads outside the project folder".to_string());
    }
    Ok((path.to_string(), full))
}

fn extension(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase()
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{} KB", b / 1024),
        b => format!("{} bytes", b),
    }
}

/// A file of this run's own to convert into, under the temp folder.
fn scratch(stem: &str, extension: &str) -> Result<PathBuf, String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join("docent-media");
    std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make {} ({})", dir.display(), e))?;
    let stem: String = stem.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).take(60).collect();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Ok(dir.join(format!("{}-{}-{}.{}", stem, std::process::id(), n, extension)))
}

/// What a program printed, and whether it ended well.
struct Ran {
    ok: bool,
    out: Vec<u8>,
    err: String,
}

/// Run `command` to its end, or stop it at `LIMIT`. `None` when it couldn't
/// be started.
fn run_command(command: &mut Command) -> Option<Ran> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    // Read as it writes: a full pipe would hold it up for good.
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < LIMIT => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    match status {
        Some(status) => Some(Ran { ok: status.success(), out, err }),
        None => Some(Ran { ok: false, out, err: format!("stopped after {}s", LIMIT.as_secs()) }),
    }
}

/// The first line of what a failed program said, for the agent.
fn said(ran: &Ran) -> String {
    let text = if ran.err.trim().is_empty() { String::from_utf8_lossy(&ran.out).into_owned() } else { ran.err.clone() };
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("it failed").chars().take(200).collect()
}

// ---------------------------------------------------------------- images

/// Image files by their extension: what `open_image` opens.
const IMAGES: [&str; 14] =
    ["png", "jpg", "jpeg", "heic", "heif", "avif", "webp", "tif", "tiff", "gif", "bmp", "jp2", "ico", "psd"];

/// Whether `path` is an image the agent takes as it is.
pub fn is_ready_image(path: &Path) -> bool {
    matches!(extension(path).as_str(), "png" | "jpg" | "jpeg")
}

/// Whether `path` is an image to convert before the agent takes it.
pub fn is_convertible_image(path: &Path) -> bool {
    !is_ready_image(path) && IMAGES.contains(&extension(path).as_str())
}

/// A way of making a JPEG of an image: the program's name, and its command
/// for `from` and `to`, or `None` when it isn't on this machine.
type Converter = (&'static str, fn(&Path, &Path) -> Option<Command>);

fn program(name: &str) -> Option<Command> {
    on_path(name).then(|| Command::new(name))
}

fn sips(from: &Path, to: &Path) -> Option<Command> {
    let mut command = program("sips")?;
    command.args(["-s", "format", "jpeg", "-s", "formatOptions", QUALITY]);
    // `-Z` makes a small image larger too: only one over the size is fitted.
    let sides = run_command(program("sips")?.args(["-g", "pixelWidth", "-g", "pixelHeight"]).arg(from)).map(|ran| {
        let said = String::from_utf8_lossy(&ran.out).into_owned();
        said.lines().filter_map(|l| l.trim().strip_prefix("pixel")?.rsplit(' ').next()?.parse::<u32>().ok()).max()
    });
    if !matches!(sides, Some(Some(side)) if side <= LONGEST) {
        command.args(["-Z", LONGEST_SIDE]);
    }
    command.arg(from).arg("--out").arg(to);
    Some(command)
}

fn imagemagick(name: &str, from: &Path, to: &Path) -> Option<Command> {
    let mut command = program(name)?;
    // The first frame of an animation or a layered file.
    let mut first = from.as_os_str().to_os_string();
    first.push("[0]");
    // On white where it's see-through, which a JPEG can't be; nothing kept
    // of the camera's notes.
    command.arg(first).args(["-auto-orient", "-background", "white", "-alpha", "remove", "-alpha", "off"]);
    command.args(["-resize", &format!("{0}x{0}>", LONGEST_SIDE), "-strip", "-quality", QUALITY]).arg(to);
    Some(command)
}

fn magick(from: &Path, to: &Path) -> Option<Command> {
    imagemagick("magick", from, to)
}

/// ImageMagick 6. Not on Windows, whose `convert` is a disk tool.
fn convert(from: &Path, to: &Path) -> Option<Command> {
    if cfg!(windows) { None } else { imagemagick("convert", from, to) }
}

fn heif_convert(from: &Path, to: &Path) -> Option<Command> {
    if !matches!(extension(from).as_str(), "heic" | "heif" | "avif") {
        return None;
    }
    let mut command = program("heif-convert")?;
    command.args(["-q", QUALITY]).arg(from).arg(to);
    Some(command)
}

fn ffmpeg(from: &Path, to: &Path) -> Option<Command> {
    let mut command = program("ffmpeg")?;
    // Made smaller to fit, never larger.
    let fit = format!("scale='min({0},iw)':'min({0},ih)':force_original_aspect_ratio=decrease", LONGEST_SIDE);
    command.args(["-y", "-loglevel", "error", "-i"]).arg(from).args(["-frames:v", "1", "-vf", &fit]).arg(to);
    Some(command)
}

/// Windows' own codecs (WIC), which read HEIC once the HEIF extension from
/// the Store is installed, as Photos has it.
fn windows_codecs(from: &Path, to: &Path) -> Option<Command> {
    if !cfg!(windows) {
        return None;
    }
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName PresentationCore; \
        $in = [IO.File]::OpenRead($env:DOCENT_IMAGE_FROM); \
        try { $decoder = [Windows.Media.Imaging.BitmapDecoder]::Create($in, 'PreservePixelFormat', 'OnLoad') } finally { $in.Close() }; \
        $encoder = New-Object Windows.Media.Imaging.JpegBitmapEncoder; $encoder.QualityLevel = 85; \
        $encoder.Frames.Add($decoder.Frames[0]); \
        $out = [IO.File]::Create($env:DOCENT_IMAGE_TO); try { $encoder.Save($out) } finally { $out.Close() }";
    let mut command = Command::new(if on_path("pwsh") { "pwsh" } else { "powershell" });
    command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", SCRIPT]);
    command.env("DOCENT_IMAGE_FROM", from).env("DOCENT_IMAGE_TO", to);
    Some(command)
}

/// The converters, the system's own first.
const CONVERTERS: [Converter; 6] = [
    ("sips", sips),
    ("magick", magick),
    ("convert", convert),
    ("heif-convert", heif_convert),
    ("PowerShell", windows_codecs),
    ("ffmpeg", ffmpeg),
];

/// A JPEG of the image at `from`, in the temp folder, and the program that
/// made it; an error naming what was tried, or what to install.
pub fn to_jpeg(from: &Path) -> Result<(PathBuf, &'static str), String> {
    let stem = from.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    let to = scratch(stem, "jpg")?;
    let mut tried = Vec::new();
    for (name, converter) in CONVERTERS {
        let Some(mut command) = converter(from, &to) else { continue };
        let Some(ran) = run_command(&mut command) else { continue };
        if ran.ok && std::fs::metadata(&to).is_ok_and(|m| m.len() > 0) {
            return Ok((to, name));
        }
        let _ = std::fs::remove_file(&to);
        tried.push(format!("{}: {}", name, said(&ran)));
    }
    let kind = extension(from).to_uppercase();
    if tried.is_empty() {
        let install = if cfg!(windows) {
            "install ImageMagick (`winget install ImageMagick.ImageMagick`)"
        } else if cfg!(target_os = "macos") {
            "install ImageMagick (`brew install imagemagick`)"
        } else {
            "install ImageMagick (`magick`) or libheif's `heif-convert`"
        };
        return Err(format!("nothing on this machine converts {} images; {}", kind, install));
    }
    Err(format!("couldn't be converted from {} ({})", kind, tried.join("; ")))
}

/// The width and height of a PNG or JPEG, read from its header.
fn pixels(path: &Path) -> Option<(u32, u32)> {
    let mut head = Vec::new();
    std::fs::File::open(path).ok()?.take(256 * 1024).read_to_end(&mut head).ok()?;
    let be = |at: usize, n: usize| head.get(at..at + n).map(|b| b.iter().fold(0u32, |sum, byte| sum << 8 | *byte as u32));
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be(16, 4)?, be(20, 4)?));
    }
    if !head.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    // The segments in turn, to the frame's own, which has the size.
    let mut at = 2;
    loop {
        let marker = *head.get(at + 1)?;
        if *head.get(at)? != 0xFF {
            return None;
        }
        match marker {
            0xFF => at += 1,
            0xD8 | 0x01 | 0xD0..=0xD7 => at += 2,
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => return Some((be(at + 7, 2)?, be(at + 5, 2)?)),
            _ => at += 2 + be(at + 2, 2)? as usize,
        }
    }
}

/// The image at `from` as the agent is given it: a small JPEG in the temp
/// folder and the program that made it, or the image as it is, with no
/// program, when it's one the agent takes and nothing here makes it smaller.
pub fn simplify(from: &Path) -> Result<(PathBuf, Option<&'static str>), String> {
    let ready = is_ready_image(from);
    // Small already: the tokens go by the pixels, and it has few.
    if ready && pixels(from).is_some_and(|(wide, high)| wide.max(high) <= LONGEST) {
        return Ok((from.to_path_buf(), None));
    }
    let bytes = |path: &Path| std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
    match to_jpeg(from) {
        // The JPEG of it came out no lighter.
        Ok((made, _)) if ready && bytes(&made) >= bytes(from) => {
            let _ = std::fs::remove_file(&made);
            Ok((from.to_path_buf(), None))
        }
        Ok((made, with)) => Ok((made, Some(with))),
        Err(_) if ready => Ok((from.to_path_buf(), None)),
        Err(why) => Err(why),
    }
}

fn open_image(path: &str, full: &Path) -> Done {
    let unopened = || format!("Couldn't open {}", path);
    if !full.is_file() {
        return Done::failed(format!("`{}`: no such file", path), unopened());
    }
    if !is_ready_image(full) && !is_convertible_image(full) {
        return Done::failed(format!("`{}` isn't an image this opens ({})", path, IMAGES.join(", ")), unopened());
    }
    let (attach, how) = match simplify(full) {
        Ok((made, Some(with))) if is_ready_image(full) => {
            let before = std::fs::metadata(full).map(|m| m.len()).unwrap_or_default();
            (made, format!(", made smaller from {} with {}", size(before), with))
        }
        Ok((made, Some(with))) => (made, format!(", converted from {} to JPEG with {}", extension(full).to_uppercase(), with)),
        Ok((as_it_is, None)) => (as_it_is, String::new()),
        Err(why) => return Done::failed(format!("`{}` {}", path, why), unopened()),
    };
    let bytes = std::fs::metadata(&attach).map(|m| m.len()).unwrap_or_default();
    Done {
        result: format!(
            "`{}` is attached to this message as an image ({}{}). You can't see it yourself: call the `{}` tool with \
             what you need from it, and answer from what it returns.",
            path,
            size(bytes),
            how,
            IMAGE_READ
        ),
        note: format!("Opened {}", path),
        attach: Some(attach),
    }
}

// ------------------------------------------------------------------ PDFs

/// The pages `asked` names, 1-based, both ends kept: `3`, `3-7`, `3–7`,
/// `3 to 7`. The last is `None` for an open end, as `3-`.
fn page_range(asked: &str) -> Result<(usize, Option<usize>), String> {
    let cleaned = asked.to_ascii_lowercase().replace("pages", "").replace("page", "").replace("to", "-").replace(['–', '—'], "-");
    let mut ends = cleaned.splitn(2, '-').map(str::trim);
    let number = |text: &str| text.parse::<usize>().ok().filter(|n| *n > 0);
    let wrong = || format!("`pages` is `{}`: give one page, as `3`, or a run, as `3-7`", asked);
    let first = ends.next().and_then(number).ok_or_else(wrong)?;
    match ends.next() {
        None => Ok((first, Some(first))),
        Some("") => Ok((first, None)),
        Some(last) => match number(last) {
            Some(last) if last >= first => Ok((first, Some(last))),
            _ => Err(wrong()),
        },
    }
}

/// What macOS reads a PDF with, having PDFKit and a JavaScript to call it
/// from: the page count on the first line, then the pages, a form feed
/// between them.
const PDFKIT: &str = "ObjC.import('Quartz');
function run(argv) {
  const doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(argv[0]));
  if (doc.isNil()) { throw new Error('not a PDF that opens'); }
  const n = doc.pageCount;
  const a = Math.max(1, parseInt(argv[1]) || 1), b = Math.min(n, parseInt(argv[2]) || n);
  const out = [];
  for (let i = a; i <= b; i++) { const s = doc.pageAtIndex(i - 1).string; out.push(s.isNil() ? '' : ObjC.unwrap(s)); }
  return n + '\\n' + out.join('\\f');
}";

/// The text of a PDF's pages from `first` to `last`, and how many it has
/// when that's known.
struct Extracted {
    pages: Vec<String>,
    total: Option<usize>,
    with: &'static str,
}

/// Why a PDF's text wasn't had.
enum Unread {
    /// No program here reads one.
    NoTool,
    Failed(String),
}

fn pages_of(text: &str) -> Vec<String> {
    let mut pages: Vec<String> = text.split('\u{c}').map(|p| p.trim_matches(|c| c == '\n' || c == '\r').to_string()).collect();
    // `pdftotext` ends every page with a form feed, the last too.
    if pages.len() > 1 && pages.last().is_some_and(|p| p.trim().is_empty()) {
        pages.pop();
    }
    pages
}

fn extract(full: &Path, first: usize, last: Option<usize>) -> Result<Extracted, Unread> {
    let mut tried = Vec::new();
    if let Some(mut command) = program("pdftotext") {
        // Counted first: `pdftotext` refuses a first page past the last as
        // a command-line error, which would read as a PDF it couldn't read
        // rather than a page it doesn't have.
        let total: Option<usize> = program("pdfinfo").and_then(|mut info| run_command(info.arg(full))).and_then(|ran| {
            let text = String::from_utf8_lossy(&ran.out).into_owned();
            text.lines().find_map(|l| l.strip_prefix("Pages:")?.trim().parse().ok())
        });
        if total.is_some_and(|total| first > total) {
            return Ok(Extracted { pages: Vec::new(), total, with: "pdftotext" });
        }
        command.args(["-layout", "-enc", "UTF-8", "-f", &first.to_string()]);
        if let Some(last) = last {
            command.args(["-l", &last.to_string()]);
        }
        command.arg(full).arg("-");
        match run_command(&mut command) {
            Some(ran) if ran.ok => {
                return Ok(Extracted { pages: pages_of(&String::from_utf8_lossy(&ran.out)), total, with: "pdftotext" });
            }
            Some(ran) => tried.push(format!("pdftotext: {}", said(&ran))),
            None => {}
        }
    }
    if cfg!(target_os = "macos")
        && let Some(mut command) = program("osascript")
    {
        command.args(["-l", "JavaScript", "-e", PDFKIT]).arg(full).arg(first.to_string());
        command.arg(last.map_or_else(String::new, |l| l.to_string()));
        match run_command(&mut command) {
            Some(ran) if ran.ok => {
                let text = String::from_utf8_lossy(&ran.out).into_owned();
                let (count, body) = text.split_once('\n').unwrap_or((text.as_str(), ""));
                // `osascript` ends what it prints with a line break.
                let body = body.strip_suffix('\n').unwrap_or(body);
                return Ok(Extracted { pages: pages_of(body), total: count.trim().parse().ok(), with: "PDFKit" });
            }
            Some(ran) => tried.push(format!("PDFKit: {}", said(&ran))),
            None => {}
        }
    }
    if let Some(mut command) = program("mutool") {
        command.args(["draw", "-F", "txt", "-o", "-"]).arg(full);
        command.arg(format!("{}-{}", first, last.map_or_else(|| "N".to_string(), |l| l.to_string())));
        match run_command(&mut command) {
            Some(ran) if ran.ok => {
                return Ok(Extracted { pages: pages_of(&String::from_utf8_lossy(&ran.out)), total: None, with: "mutool" });
            }
            Some(ran) => tried.push(format!("mutool: {}", said(&ran))),
            None => {}
        }
    }
    if tried.is_empty() { Err(Unread::NoTool) } else { Err(Unread::Failed(tried.join("; "))) }
}

fn read_pdf(path: &str, full: &Path, pages: Option<&str>, budget: usize) -> Done {
    let unread = || format!("Couldn't read {}", path);
    if !full.is_file() {
        return Done::failed(format!("`{}`: no such file", path), unread());
    }
    let is_pdf = std::fs::File::open(full).is_ok_and(|mut file| {
        let mut head = [0u8; 1024];
        let n = file.read(&mut head).unwrap_or(0);
        head[..n].windows(5).any(|w| w == b"%PDF-")
    });
    if !is_pdf {
        return Done::failed(format!("`{}` isn't a PDF", path), unread());
    }
    let (first, last) = match pages.map(str::trim).filter(|p| !p.is_empty()) {
        Some(asked) => match page_range(asked) {
            Ok(range) => range,
            Err(why) => return Done::failed(why, unread()),
        },
        None => (1, None),
    };
    let extracted = match extract(full, first, last) {
        Ok(extracted) => extracted,
        // Nothing here reads one: the agent's own parser does, of a file
        // attached to the turn.
        Err(Unread::NoTool) => {
            return Done {
                result: format!(
                    "No program on this machine reads a PDF's text (`pdftotext`, of poppler, would), so `{}` is \
                     attached to this message instead: its text comes with the message from now on. Answer from that.",
                    path
                ),
                note: format!("Attached {}", path),
                attach: Some(full.to_path_buf()),
            };
        }
        Err(Unread::Failed(why)) => return Done::failed(format!("`{}` couldn't be read ({})", path, why), unread()),
    };
    let total = extracted.total;
    if total.is_some_and(|total| first > total) {
        return Done::failed(format!("`{}` has {} pages; there's no page {}", path, total.unwrap_or_default(), first), unread());
    }
    let (mut text, mut shown_to) = (String::new(), first.saturating_sub(1));
    let mut cut_short = false;
    for (i, page) in extracted.pages.iter().enumerate() {
        let number = first + i;
        let piece = format!("\n--- page {} ---\n{}\n", number, page);
        if !text.is_empty() && text.len() + piece.len() > budget {
            break;
        }
        if piece.len() > budget {
            // One page longer than a call returns: its start.
            let mut end = budget.min(piece.len());
            while !piece.is_char_boundary(end) {
                end -= 1;
            }
            text.push_str(&piece[..end]);
            text.push_str("\n[the page goes on: more than one call returns]\n");
            cut_short = true;
        } else {
            text.push_str(&piece);
        }
        shown_to = number;
    }
    if extracted.pages.iter().all(|p| p.trim().is_empty()) {
        return Done {
            result: format!(
                "`{}`: no text in {}. A scanned PDF is pictures of its pages, which this can't read.",
                path,
                match total {
                    Some(total) => format!("its {} pages", total),
                    None => "these pages".to_string(),
                }
            ),
            note: format!("Read {}: no text in it", path),
            attach: None,
        };
    }
    let read_to = first + extracted.pages.len() - 1;
    let of = total.map_or_else(String::new, |t| format!(" of {}", t));
    let span = if shown_to > first { format!("pages {}-{}", first, shown_to) } else { format!("page {}", first) };
    let more = shown_to < read_to || total.is_some_and(|t| last.is_none() && shown_to < t);
    let rest = if more && !cut_short {
        format!("; for more, call again with `pages`: \"{}-\"", shown_to + 1)
    } else {
        String::new()
    };
    Done {
        result: format!("`{}` ({}{}, read with {}{})\n{}", path, span, of, extracted.with, rest, text),
        note: format!("Read {} ({}{})", path, span, of),
        attach: None,
    }
}

/// The page a PDF is printed from, of markdown `body` already made HTML.
fn page(title: &str, base: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>{title}</title><base href=\"{base}\">\n<style>\n\
         @page {{ size: A4; margin: 20mm 18mm; }}\n\
         body {{ font: 11pt/1.5 -apple-system, 'Segoe UI', Helvetica, Arial, sans-serif; color: #111; }}\n\
         h1, h2, h3, h4 {{ line-height: 1.25; margin: 1.4em 0 0.5em; page-break-after: avoid; }}\n\
         h1 {{ font-size: 22pt; }} h2 {{ font-size: 16pt; }} h3 {{ font-size: 13pt; }}\n\
         pre, code {{ font: 9.5pt/1.4 ui-monospace, Menlo, Consolas, monospace; }}\n\
         pre {{ background: #f4f4f4; padding: 8pt; border-radius: 4pt; white-space: pre-wrap; page-break-inside: avoid; }}\n\
         table {{ border-collapse: collapse; margin: 1em 0; }}\n\
         th, td {{ border: 1px solid #bbb; padding: 4pt 8pt; text-align: left; vertical-align: top; }}\n\
         th {{ background: #f0f0f0; }}\n\
         img {{ max-width: 100%; }}\n\
         blockquote {{ margin-left: 0; padding-left: 12pt; border-left: 3pt solid #ccc; color: #444; }}\n\
         </style></head>\n<body>\n{body}\n</body></html>\n"
    )
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// `text` as the HTML page to print: one that's HTML already as it is,
/// markdown laid out. `base` is where its relative links and images are
/// looked for.
fn as_html(text: &str, html: bool, title: Option<&str>, base: &str) -> String {
    let start = text.trim_start().get(..15).unwrap_or(text.trim_start()).to_ascii_lowercase();
    if html || start.starts_with("<!doctype") || start.starts_with("<html") {
        return text.to_string();
    }
    use pulldown_cmark::{Options, Parser, html::push_html};
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_FOOTNOTES;
    let mut body = String::new();
    push_html(&mut body, Parser::new_ext(text, options));
    let heading = text.lines().find_map(|l| l.strip_prefix("# ")).map(str::trim);
    let title = title.map(str::trim).filter(|t| !t.is_empty()).or(heading).unwrap_or("Document");
    page(&escaped(title), base, &body)
}

/// The browsers that print a page to a PDF with no window: Chrome and those
/// built on it, where they're installed.
fn browsers() -> Vec<(&'static str, PathBuf)> {
    let mut found = Vec::new();
    if cfg!(target_os = "macos") {
        for (name, app) in [
            ("Google Chrome", "Google Chrome.app/Contents/MacOS/Google Chrome"),
            ("Chromium", "Chromium.app/Contents/MacOS/Chromium"),
            ("Microsoft Edge", "Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            ("Brave", "Brave Browser.app/Contents/MacOS/Brave Browser"),
        ] {
            let homes = [Some(PathBuf::from("/Applications")), std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Applications"))];
            found.extend(homes.into_iter().flatten().map(|dir| (name, dir.join(app))));
        }
    } else if cfg!(windows) {
        for (name, exe) in [
            ("Microsoft Edge", "Microsoft\\Edge\\Application\\msedge.exe"),
            ("Google Chrome", "Google\\Chrome\\Application\\chrome.exe"),
            ("Brave", "BraveSoftware\\Brave-Browser\\Application\\brave.exe"),
        ] {
            let roots = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"];
            found.extend(roots.iter().filter_map(std::env::var_os).map(|root| (name, PathBuf::from(root).join(exe))));
        }
    }
    found.retain(|(_, path)| path.is_file());
    for (name, program) in [
        ("Google Chrome", "google-chrome"),
        ("Google Chrome", "google-chrome-stable"),
        ("Chromium", "chromium"),
        ("Chromium", "chromium-browser"),
        ("Microsoft Edge", "microsoft-edge"),
        ("Brave", "brave-browser"),
    ] {
        if on_path(program) {
            found.push((name, PathBuf::from(program)));
        }
    }
    found
}

/// Print the page at `html` to `pdf` with what this machine has: the
/// program that did it, or what was tried.
fn print(html: &Path, pdf: &Path) -> Result<&'static str, String> {
    let made = |pdf: &Path| std::fs::read(pdf).is_ok_and(|bytes| bytes.starts_with(b"%PDF"));
    let mut tried = Vec::new();
    let attempt = |name: &'static str, command: &mut Command, tried: &mut Vec<String>| -> bool {
        let Some(ran) = run_command(command) else { return false };
        if made(pdf) {
            return true;
        }
        tried.push(format!("{}: {}", name, said(&ran)));
        false
    };
    for (name, browser) in browsers() {
        // A profile of its own: the user's browser, open, isn't touched.
        let profile = std::env::temp_dir().join("docent-media").join(format!("browser-{}", std::process::id()));
        let mut command = Command::new(&browser);
        command.args(["--headless", "--disable-gpu", "--no-first-run", "--no-default-browser-check", "--no-pdf-header-footer"]);
        command.arg(format!("--user-data-dir={}", profile.display()));
        command.arg(format!("--print-to-pdf={}", pdf.display()));
        command.arg(crate::links::file_url(html));
        let done = attempt(name, &mut command, &mut tried);
        let _ = std::fs::remove_dir_all(&profile);
        if done {
            return Ok(name);
        }
    }
    if let Some(mut command) = program("wkhtmltopdf") {
        command.args(["--quiet", "--enable-local-file-access"]).arg(html).arg(pdf);
        if attempt("wkhtmltopdf", &mut command, &mut tried) {
            return Ok("wkhtmltopdf");
        }
    }
    if let Some(mut command) = program("weasyprint") {
        command.arg(html).arg(pdf);
        if attempt("WeasyPrint", &mut command, &mut tried) {
            return Ok("WeasyPrint");
        }
    }
    if let Some(mut command) = program("pandoc") {
        command.arg(html).arg("-o").arg(pdf);
        if attempt("pandoc", &mut command, &mut tried) {
            return Ok("pandoc");
        }
    }
    for office in ["soffice", "libreoffice"] {
        let (Some(mut command), Some(dir), Some(stem)) = (program(office), pdf.parent(), html.file_stem()) else { continue };
        command.args(["--headless", "--convert-to", "pdf", "--outdir"]).arg(dir).arg(html);
        // It names the PDF after the page it's made of.
        let named = dir.join(stem).with_extension("pdf");
        let ran = run_command(&mut command);
        if named != pdf && named.is_file() {
            let _ = std::fs::rename(&named, pdf);
        }
        if made(pdf) {
            return Ok("LibreOffice");
        }
        if let Some(ran) = ran {
            tried.push(format!("LibreOffice: {}", said(&ran)));
        }
    }
    if tried.is_empty() {
        Err("nothing on this machine makes a PDF: it takes Chrome, Chromium, Edge or Brave, or `wkhtmltopdf`, `weasyprint`, `pandoc` or LibreOffice".to_string())
    } else {
        Err(format!("the PDF couldn't be made ({})", tried.join("; ")))
    }
}

fn write_pdf(root: &Path, path: &str, full: &Path, arguments: &Value) -> Done {
    let unwritten = || format!("Couldn't write {}", path);
    if extension(full) != "pdf" {
        return Done::failed(format!("`{}` isn't a `.pdf` path; give the PDF to write, as `docs/report.pdf`", path), unwritten());
    }
    if full.is_dir() {
        return Done::failed(format!("`{}` is a folder", path), unwritten());
    }
    let content = arguments["content"].as_str().filter(|c| !c.trim().is_empty());
    let source = arguments["source"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let (text, html) = match (content, source) {
        (Some(content), _) => (content.to_string(), false),
        (None, Some(source)) => {
            let (source, from) = match inside(root, source) {
                Ok(found) => found,
                Err(why) => return Done::failed(format!("`{}`: {}", source, why), unwritten()),
            };
            match std::fs::read(&from) {
                Ok(bytes) if bytes.contains(&0) => {
                    return Done::failed(format!("`{}` isn't text; `source` is a markdown, text or HTML file", source), unwritten());
                }
                Ok(bytes) => (String::from_utf8_lossy(&bytes).into_owned(), matches!(extension(&from).as_str(), "html" | "htm")),
                // A file of the same reply isn't written yet when its calls run.
                Err(_) => {
                    return Done::failed(
                        format!(
                            "`{}`: no such file. A file written in the same reply as this call isn't there yet: give \
                             the text as `content`, or call again in your next reply",
                            source
                        ),
                        unwritten(),
                    );
                }
            }
        }
        (None, None) => {
            return Done::failed("nothing to write: give the document as `content` (markdown or HTML), or a file as `source`".to_string(), unwritten());
        }
    };
    // Relative images and links are the project's.
    let base = format!("{}/", crate::links::file_url(root).trim_end_matches('/'));
    let page = as_html(&text, html, arguments["title"].as_str(), &base);
    let stem = full.file_stem().and_then(|s| s.to_str()).unwrap_or("document");
    let made = scratch(stem, "html").and_then(|html| {
        std::fs::write(&html, &page).map_err(|e| format!("couldn't write {} ({})", html.display(), e))?;
        let pdf = html.with_extension("pdf");
        let with = print(&html, &pdf);
        let _ = std::fs::remove_file(&html);
        with.map(|with| (pdf, with))
    });
    let (pdf, with) = match made {
        Ok(made) => made,
        Err(why) => return Done::failed(why, unwritten()),
    };
    let replaced = full.is_file();
    let placed = full
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| std::fs::copy(&pdf, full).map(|_| ()));
    let _ = std::fs::remove_file(&pdf);
    if let Err(e) = placed {
        return Done::failed(format!("`{}` couldn't be written ({})", path, e), unwritten());
    }
    let bytes = std::fs::metadata(full).map(|m| m.len()).unwrap_or_default();
    let did = if replaced { "Replaced" } else { "Wrote" };
    Done {
        result: format!("{} `{}` ({}), printed with {}.", did, path, size(bytes), with),
        note: format!("{} {} ({})", did, path, size(bytes)),
        attach: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tools_are_offered_by_name_with_a_path_each() {
        let tools = tools();
        let names: Vec<&str> = tools.iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
        assert_eq!(names, [IMAGE_TOOL, PDF_READ_TOOL, PDF_WRITE_TOOL]);
        for tool in &tools {
            assert_eq!(tool["function"]["parameters"]["required"], json!(["path"]));
            assert!(is_tool(tool["function"]["name"].as_str().unwrap()));
        }
        assert!(!is_tool("explore") && !is_tool(IMAGE_READ), "the agent's own tool isn't taken over");
    }

    #[test]
    fn paths_stay_in_the_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        assert_eq!(inside(root, "./docs/a.pdf").unwrap().0, "docs/a.pdf");
        // In full, as the prompt shows the folder.
        assert_eq!(inside(root, &root.join("docs/a.pdf").display().to_string()).unwrap().0, "docs/a.pdf");
        // A folder not made yet, for a file to write.
        assert_eq!(inside(root, "out/new/report.pdf").unwrap().0, "out/new/report.pdf");
        assert!(inside(root, "../secrets.pdf").is_err());
        assert!(inside(root, "/etc/passwd").is_err());
        assert!(inside(root, "").is_err());
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
            assert!(inside(root, "link/report.pdf").unwrap_err().contains("outside the project folder"));
        }
    }

    #[test]
    fn a_call_says_what_is_wrong_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("notes.txt"), "hello").unwrap();
        let result = |name: &str, arguments: &str| run(name, root, arguments, 4_000, &[]).result;
        assert!(result(IMAGE_TOOL, "{").starts_with("Error: the arguments aren't valid JSON"));
        assert!(result(IMAGE_TOOL, "{}").starts_with("Error: no `path` given"));
        assert!(result(IMAGE_TOOL, r#"{"path": "gone.heic"}"#).contains("no such file"));
        assert!(result(IMAGE_TOOL, r#"{"path": "notes.txt"}"#).contains("isn't an image"));
        assert!(result(PDF_READ_TOOL, r#"{"path": "notes.txt"}"#).contains("isn't a PDF"));
        assert!(result(PDF_READ_TOOL, r#"{"path": "../x.pdf"}"#).contains("inside it"));
        assert!(result(PDF_WRITE_TOOL, r#"{"path": "notes.txt", "content": "x"}"#).contains("isn't a `.pdf` path"));
        assert!(result(PDF_WRITE_TOOL, r#"{"path": "a.pdf"}"#).contains("nothing to write"));
        let later = result(PDF_WRITE_TOOL, r#"{"path": "a.pdf", "source": "draft.md"}"#);
        assert!(later.contains("isn't there yet"), "{}", later);
        assert!(!root.join("a.pdf").exists());
    }

    #[test]
    fn a_file_dropped_on_the_prompt_is_read_by_its_name() {
        let (project, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let dropped = vec![elsewhere.path().join("brief.pdf")];
        std::fs::write(&dropped[0], b"not a pdf").unwrap();
        let read = |dropped: &[PathBuf]| run(PDF_READ_TOOL, project.path(), r#"{"path": "brief.pdf"}"#, 4_000, dropped).result;
        // Not in the folder: found where it was dropped from, by its name
        // or its full path.
        assert!(read(&[]).starts_with("Error: `brief.pdf`: no such file"));
        assert_eq!(read(&dropped), "Error: `brief.pdf` isn't a PDF");
        let full = serde_json::json!({"path": dropped[0]}).to_string();
        assert_eq!(run(PDF_READ_TOOL, project.path(), &full, 4_000, &dropped).result, "Error: `brief.pdf` isn't a PDF");
        assert_eq!(dropped_named(&dropped, "other.pdf"), None);
        // One written is the project's, and so is one read that's there.
        let written = run(PDF_WRITE_TOOL, project.path(), r#"{"path": "brief.pdf"}"#, 4_000, &dropped);
        assert_eq!(std::fs::read(&dropped[0]).unwrap(), b"not a pdf", "{}", written.result);
        std::fs::remove_file(project.path().join("brief.pdf")).ok();
        std::fs::write(project.path().join("brief.pdf"), b"%PDF-").unwrap();
        assert!(!read(&dropped).contains("isn't a PDF"));
    }

    #[test]
    fn an_image_the_agent_takes_is_attached_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.PNG"), b"png").unwrap();
        // The path by another name, as a model gives it.
        let done = run(IMAGE_TOOL, dir.path(), r#"{"file": "shot.PNG"}"#, 4_000, &[]);
        assert_eq!(done.attach.as_deref(), Some(dir.path().join("shot.PNG").as_path()));
        assert_eq!(done.note, "Opened shot.PNG");
        assert!(done.result.contains("call the `image_read` tool"), "{}", done.result);
        assert!(is_convertible_image(Path::new("IMG_0001.HEIC")) && !is_convertible_image(Path::new("a.jpeg")));
        assert!(!is_convertible_image(Path::new("a.pdf")) && !is_ready_image(Path::new("a.webp")));
        assert_eq!(tool_for(Path::new("docs/Spec.PDF")), Some(PDF_READ_TOOL));
        assert_eq!(tool_for(Path::new("a.webp")), Some(IMAGE_TOOL));
        assert_eq!(tool_for(Path::new("a.bin")), None);
    }

    #[test]
    fn pages_are_asked_for_one_or_a_run() {
        assert_eq!(page_range("3"), Ok((3, Some(3))));
        assert_eq!(page_range("3-7"), Ok((3, Some(7))));
        assert_eq!(page_range(" pages 3 – 7 "), Ok((3, Some(7))));
        assert_eq!(page_range("3 to 7"), Ok((3, Some(7))));
        assert_eq!(page_range("12-"), Ok((12, None)));
        for wrong in ["0", "7-3", "all", "-4", ""] {
            assert!(page_range(wrong).is_err(), "{}", wrong);
        }
    }

    #[test]
    fn a_pdfs_text_splits_into_its_pages() {
        assert_eq!(pages_of("one\n\u{c}two\n\u{c}"), ["one", "two"]);
        assert_eq!(pages_of("one\u{c}\u{c}three"), ["one", "", "three"]);
        assert_eq!(pages_of("only"), ["only"]);
    }

    #[test]
    fn markdown_is_laid_out_as_a_page_and_html_is_left_as_it_is() {
        let html = as_html("# Q3 <report>\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n~~old~~", false, None, "file:///p/");
        assert!(html.contains("<title>Q3 &lt;report&gt;</title>"), "{}", html);
        assert!(html.contains("<base href=\"file:///p/\">") && html.contains("<table>") && html.contains("<del>old</del>"), "{}", html);
        assert!(as_html("plain", false, Some("Notes"), "file:///p/").contains("<title>Notes</title>"));
        let whole = "<!DOCTYPE html><html><body>hi</body></html>";
        assert_eq!(as_html(whole, false, None, "file:///p/"), whole);
        assert_eq!(as_html("<p>part</p>", true, None, "file:///p/"), "<p>part</p>");
    }

    /// With this machine's own programs, where it has them: an image made a
    /// JPEG, a PDF written, and its text read back.
    #[test]
    fn an_image_is_converted_and_a_pdf_written_and_read_where_the_machine_can() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A 1x1 BMP, which every converter reads.
        let mut bmp = vec![b'B', b'M', 58, 0, 0, 0, 0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 24, 0];
        bmp.extend([0u8; 24]);
        bmp.extend([0, 0, 255, 0]);
        std::fs::write(root.join("dot.bmp"), &bmp).unwrap();
        let done = run(IMAGE_TOOL, root, r#"{"path": "dot.bmp"}"#, 4_000, &[]);
        match &done.attach {
            Some(jpeg) => {
                let bytes = std::fs::read(jpeg).unwrap();
                assert!(bytes.starts_with(&[0xFF, 0xD8]), "a JPEG");
                assert!(done.result.contains("converted from BMP to JPEG with"), "{}", done.result);
                let _ = std::fs::remove_file(jpeg);
            }
            None => assert!(done.result.starts_with("Error: `dot.bmp`"), "{}", done.result),
        }

        // A large PNG is made a small JPEG; the small one it came to is
        // left as it is.
        let big = root.join("big.png");
        let made = program("magick").and_then(|mut c| run_command(c.args(["-size", "3000x2000", "plasma:"]).arg(&big)));
        if made.is_some_and(|ran| ran.ok) {
            let done = run(IMAGE_TOOL, root, r#"{"path": "big.png"}"#, 4_000, &[]);
            let small = done.attach.expect("attached");
            assert_ne!(small, big);
            assert!(done.result.contains("made smaller from"), "{}", done.result);
            assert!(std::fs::metadata(&small).unwrap().len() < std::fs::metadata(&big).unwrap().len() / 4);
            let kept = root.join("small.jpg");
            std::fs::rename(&small, &kept).unwrap();
            assert_eq!(pixels(&big), Some((3000, 2000)));
            assert!(pixels(&kept).is_some_and(|(wide, high)| wide.max(high) == LONGEST), "{:?}", pixels(&kept));
            assert_eq!(simplify(&kept), Ok((kept.clone(), None)));
        }

        let written = run(PDF_WRITE_TOOL, root, r##"{"path": "out/report.pdf", "content": "# Report\n\nThe quick brown fox."}"##, 4_000, &[]);
        if written.result.starts_with("Error: nothing on this machine makes a PDF") {
            return;
        }
        assert!(written.result.starts_with("Wrote `out/report.pdf`"), "{}", written.result);
        assert!(std::fs::read(root.join("out/report.pdf")).unwrap().starts_with(b"%PDF"));
        let again = r##"{"path": "out/report.pdf", "content": "# Report\n\nThe quick brown fox."}"##;
        assert!(run(PDF_WRITE_TOOL, root, again, 4_000, &[]).result.starts_with("Replaced"));

        let read = run(PDF_READ_TOOL, root, r#"{"path": "out/report.pdf", "pages": "1"}"#, 4_000, &[]);
        // Nothing here reads a PDF's text: attached for the agent to.
        if read.attach.is_some() {
            return;
        }
        assert!(read.result.contains("--- page 1 ---") && read.result.contains("The quick brown fox."), "{}", read.result);
        assert!(read.note.starts_with("Read out/report.pdf (page 1"), "{}", read.note);
        assert!(run(PDF_READ_TOOL, root, r#"{"path": "out/report.pdf", "pages": "9"}"#, 4_000, &[]).result.contains("no page 9"));
    }
}
