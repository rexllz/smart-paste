//! `smart-paste shot`: screenshot of an area, with the long picture as an afterthought, as
//! on a phone, and a small picture of every new screenshot in the corner of the screen, as
//! on a Mac.
//!
//! Drag a rectangle and that area is on the clipboard as it was. For a few seconds a small
//! bar next to it offers to go on: hold one button to scroll down, the other to scroll to
//! the right; the check mark, Enter or Escape puts the bar away at once. While the button
//! is held the tool turns the wheel for the window in the
//! area, copies the area again and again and joins the copies into one long picture, which
//! replaces the first one. It ends when the button comes up, or at the end of the page.
//!
//! It looks only at pixels and sends only wheel events, so it works with any window.
//!
//! `--watch` runs as a service: every picture that appears in the screenshot folder, from
//! this tool or any other, is shown small in the corner for a few seconds. It can be
//! saved, opened, or dragged into another window as a file.
mod stitch;
mod thumb;
mod wl;

use crate::Res;
use std::{
    env,
    fs::{self, File},
    io::BufWriter,
    os::unix::{
        ffi::OsStrExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};
use stitch::{Frame, Step, Stitcher};
use wl::{Area, Button, Screen};

const HELP: &str = "Usage: smart-paste shot [--no-copy]
       smart-paste shot --area \"X,Y WxH\" [--output NAME] [--sideways] [--no-copy]
       smart-paste shot --watch
       smart-paste shot --thumb FILE

Drag an area for a screenshot on the clipboard. Hold a button on the bar that
follows to scroll the window in the area and join one long picture, or
click the check mark or press Enter or Escape to be done at once.
--no-copy leaves the clipboard alone.
--area scrolls a known area to its end, without dragging.
--watch shows every new screenshot small in the corner of the screen.
--thumb shows this picture there.
SMART_PASTE_LOG=1 prints what every copy of the area did.";

/// Why a long picture ended when the mouse button came up.
const RELEASED: &str = "Released";
/// How long the bar offers the long picture, unless the pointer is on it.
const OFFER: Duration = Duration::from_secs(5);
/// Pause between copies of the area. The wheel is turned again whenever the content moved
/// less than `PACE` of the area since the last copy.
const TICK: Duration = Duration::from_millis(25);
/// Shortest time between two turns of the wheel. Longer is slower and easier to stop at
/// the right place.
const TURN: Duration = Duration::from_millis(70);
/// Share of the area that the content should move between two copies. More is faster, but
/// the copies must still overlap to be lined up.
const PACE: f64 = 0.2;
/// The page has ended after this long without movement. Long enough for a busy app to
/// answer the wheel.
const END: Duration = Duration::from_millis(1200);
/// Copies in a row that may fail to line up before the long picture ends there.
const LOST_MAX: u32 = 12;
/// Largest picture kept in memory, so an endless page cannot fill it.
const MAX_BYTES: usize = 768 << 20;

struct Options {
    help: bool,
    sideways: bool,
    area: Option<[i32; 4]>,
    output: Option<String>,
    copy: bool,
    watch: bool,
    thumb: Option<PathBuf>,
}

fn options(args: impl Iterator<Item = String>) -> Res<Options> {
    let mut options = Options {
        help: false,
        sideways: false,
        area: None,
        output: None,
        copy: true,
        watch: false,
        thumb: None,
    };
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => options.help = true,
            "--sideways" => options.sideways = true,
            "--no-copy" => options.copy = false,
            "--watch" => options.watch = true,
            "--thumb" => options.thumb = Some(args.next().ok_or("--thumb needs a file")?.into()),
            "--area" => options.area = Some(area(&args.next().ok_or("--area needs \"X,Y WxH\"")?)?),
            "--output" => options.output = Some(args.next().ok_or("--output needs a monitor name")?),
            _ => return Err(HELP.into()),
        }
    }
    Ok(options)
}

/// Read "X,Y WxH", the form that slurp prints.
fn area(text: &str) -> Res<[i32; 4]> {
    let parts: Vec<i32> = text.split([',', ' ', 'x']).map(str::parse).collect::<Result<_, _>>()?;
    match parts[..] {
        [x, y, w, h] if w > 0 && h > 0 => Ok([x, y, w, h]),
        _ => Err("expected an area like \"100,200 800x600\"".into()),
    }
}

/// Where a new screenshot lies until it is either saved or `KEEP` old: `screenshots` in
/// the user's cache folder. Point the compositor's own screenshots at the same folder and
/// they are shown and cleared in the same way.
fn fresh_folder() -> Res<PathBuf> {
    let cache = env::var_os("XDG_CACHE_HOME").filter(|dir| !dir.is_empty());
    let cache = cache.map_or_else(|| home().map(|home| home.join(".cache")), |dir| Ok(dir.into()))?;
    Ok(cache.join("screenshots"))
}

/// Where a screenshot goes when the user asks to keep it: `Screenshots` in the folder
/// that the desktop names for pictures.
pub fn kept_folder() -> Res<PathBuf> {
    let pictures = text(Command::new("xdg-user-dir").arg("PICTURES"))
        .ok()
        .filter(|dir| !dir.is_empty());
    let pictures = pictures.map_or_else(|| home().map(|home| home.join("Pictures")), |dir| Ok(dir.into()))?;
    Ok(pictures.join("Screenshots"))
}

fn home() -> Res<PathBuf> {
    Ok(env::var("HOME")?.into())
}

/// How long a screenshot that nobody saved stays on the disk. It is on the clipboard
/// anyway; the file is only there to be looked at, dragged or saved.
const KEEP: Duration = Duration::from_secs(3600);

/// Delete the screenshots that nobody saved in time.
fn purge(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age > KEEP) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The small picture in the corner listens here; connecting takes it down.
pub fn thumb_socket() -> Res<PathBuf> {
    Ok(PathBuf::from(env::var("XDG_RUNTIME_DIR")?).join("smart-paste-thumb.sock"))
}

/// Show every picture that appears in the screenshot folder, whoever put it there.
fn watch() -> Res<()> {
    use rustix::fs::inotify;
    let dir = fresh_folder()?;
    fs::create_dir_all(&dir)?;
    purge(&dir);
    let fd = inotify::init(inotify::CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &fd,
        &dir,
        inotify::WatchFlags::CLOSE_WRITE | inotify::WatchFlags::MOVED_TO,
    )?;
    let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(fd, &mut buffer);
    loop {
        // Blocks until something happens in the folder.
        let event = events.next()?;
        let Some(name) = event.file_name() else {
            continue;
        };
        let file = dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        purge(&dir);
        // Whether it is a picture is for the child to find out; it leaves quietly if not.
        if let Ok(mut child) = Command::new(env::current_exe()?)
            .args(["shot", "--thumb"])
            .arg(file)
            .spawn()
        {
            // It ends by itself; somebody has to take note of that.
            std::thread::spawn(move || child.wait());
        }
    }
}

/// Run `smart-paste shot` with the arguments after that word.
pub fn run(args: impl Iterator<Item = String>) -> Res<()> {
    let options = options(args)?;
    if options.help {
        println!("{HELP}");
        return Ok(());
    }
    // A failed screenshot is started from a shortcut, where nobody reads the terminal.
    shoot(options).inspect_err(|e| notify("Screenshot failed", &e.to_string()))
}

fn shoot(options: Options) -> Res<()> {
    if options.watch {
        return watch();
    }
    if let Some(file) = &options.thumb {
        return thumb::show(file);
    }
    let socket = PathBuf::from(env::var("XDG_RUNTIME_DIR")?).join("smart-paste-shot.sock");
    // A long picture in the making listens here; connecting tells it to stop and save.
    if UnixStream::connect(&socket).is_ok() {
        return Ok(());
    }
    let mut screen = Screen::connect()?;
    let (area, sideways, picked, still) = match options.area {
        Some([x, y, w, h]) => {
            let output = match options.output.as_deref() {
                Some(name) => screen.output(name).ok_or(format!("no monitor named {name}"))?,
                None => screen
                    .only_output()
                    .ok_or("--output is needed with more than one monitor")?,
            };
            (Area { output, x, y, w, h }, options.sideways, None, None)
        }
        None => {
            let Some(picked) = screen.pick()? else {
                return Ok(());
            };
            // The ordinary screenshot is done at once, so it can be pasted right away.
            let still = save(&picked.still, "", options.copy)?;
            // The rectangle stays marked for as long as the bar is there.
            screen.highlight(&picked)?;
            // The button has to be held: the picture grows for as long as it is down.
            // The check mark, or any key, ends it here with the screenshot as it is.
            let offer = [Button::Down, Button::Right, Button::Done];
            let Some((button, pointer)) = screen.choose(&picked, &offer, OFFER)? else {
                return Ok(());
            };
            if button == Button::Done {
                return Ok(());
            }
            // The small picture of the first screenshot must not get into the long one.
            let _ = UnixStream::connect(thumb_socket()?);
            screen.begin(&picked, pointer)?;
            if button == Button::Down {
                screen.open_preview(&picked)?;
            }
            (picked.area.clone(), button == Button::Right, Some(picked), Some(still))
        }
    };
    let _ = fs::remove_file(&socket);
    let stop = UnixListener::bind(&socket)?;
    stop.set_nonblocking(true)?;
    let result = scroll(&mut screen, &area, sideways, picked.is_some(), &stop);
    let _ = fs::remove_file(&socket);
    screen.lift_veil()?;
    screen.close()?;
    let (picture, reason) = result?;
    let file = save(&picture, " long", options.copy)?;
    // The long picture takes the place of the screenshot it grew out of.
    if let Some(still) = still {
        let _ = fs::remove_file(still);
    }
    // Letting go is the normal end and needs no words; the picture shows in the corner.
    if reason != RELEASED {
        let size = format!("{reason}: {} x {} pixels", picture.w, picture.h);
        notify("Long screenshot saved", &format!("{size}\n{}", file.display()));
    }
    Ok(())
}

/// Scroll the area and join what passes through it, until the held button comes up, the
/// page ends or `stop` is connected to.
fn scroll(
    screen: &mut Screen,
    area: &Area,
    sideways: bool,
    has_bar: bool,
    stop: &UnixListener,
) -> Res<(Frame, &'static str)> {
    let grab = |screen: &mut Screen| -> Res<Frame> {
        let frame = screen.capture_area(area)?;
        Ok(if sideways { frame.transposed() } else { frame })
    };
    let first = grab(screen)?;
    let (width, side) = (first.w, first.h);
    let mut stitcher = Stitcher::new(&first);
    // Rows moved between the last two copies, and when anything last moved.
    let (mut moved, mut moved_at) = (0, Instant::now());
    // The last distance that was not zero: the best guess for the next one.
    let mut pace = 0;
    // Copies in a row that did not line up with the picture so far.
    let mut lost = 0;
    let (start, mut copies) = (Instant::now(), 1);
    screen.preview(&first.px, first.w, first.h)?;
    // SMART_PASTE_LOG=1 prints what every copy did, to see why a capture ended.
    let log = env::var_os("SMART_PASTE_LOG").is_some();
    // When the wheel was last turned.
    let mut turned = None;
    let reason = loop {
        if has_bar && screen.released()? {
            break RELEASED;
        }
        if stop.accept().is_ok() {
            break "Stopped";
        }
        if (stitcher.height() + side) * width * 3 > MAX_BYTES {
            break "Stopped at the size limit";
        }
        // Smooth scrolling carries on by itself, so only push when it slows down.
        if (moved as f64) < side as f64 * PACE && turned.is_none_or(|at: Instant| at.elapsed() >= TURN) {
            screen.scroll(1, sideways)?;
            turned = Some(Instant::now());
        }
        sleep(TICK);
        copies += 1;
        let step = stitcher.push(&grab(screen)?, (pace > 0 && lost == 0).then_some(pace));
        if log {
            eprintln!("copy {copies} at {:?}: {step:?}", start.elapsed());
        }
        match step {
            Step::Moved(rows) => {
                (moved, moved_at, lost, pace) = (rows, Instant::now(), 0, rows);
                if !sideways {
                    let (px, w, h) = stitcher.so_far();
                    screen.preview(px, w, h)?;
                }
            }
            // A copy can catch an app halfway through redrawing. Leave it out, let the page
            // come to rest and try again; only give up when it stays that way.
            Step::Lost if lost < LOST_MAX => (lost, moved) = (lost + 1, side),
            Step::Lost => break "Stopped where the frames no longer lined up",
            Step::Same => {
                (moved, lost) = (0, 0);
                if moved_at.elapsed() > END {
                    break "Reached the end";
                }
            }
        }
    };
    eprintln!("smart-paste: {reason}, {copies} copies in {:?}", start.elapsed());
    let picture = stitcher.finish();
    Ok((if sideways { picture.transposed() } else { picture }, reason))
}

/// Write the PNG next to the other screenshots and put it on the clipboard.
fn save(picture: &Frame, suffix: &str, copy: bool) -> Res<PathBuf> {
    let dir = fresh_folder()?;
    fs::create_dir_all(&dir)?;
    let name = text(Command::new("date").arg("+%Y-%m-%d %H-%M-%S"))?;
    let file = dir.join(format!("{name}{suffix}.png"));
    write_png(&file, picture)?;
    if copy {
        // wl-copy keeps serving the clipboard in the background by itself.
        let _ = Command::new("wl-copy")
            .args(["--type", "image/png"])
            .stdin(File::open(&file)?)
            .status();
    }
    Ok(file)
}

fn write_png(file: &Path, picture: &Frame) -> Res<()> {
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(file)?), picture.w as u32, picture.h as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&picture.px)?;
    writer.finish()?;
    Ok(())
}

fn text(command: &mut Command) -> Res<String> {
    let out = command.stderr(Stdio::null()).output()?;
    if !out.status.success() {
        return Err(format!("{:?} failed", command.get_program()).into());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

pub fn notify(title: &str, body: &str) {
    let _ = Command::new("notify-send")
        .args(["--app-name", "Screenshot", title, body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[test]
fn reads_the_slurp_area_form() {
    assert_eq!(area("100,200 800x600").unwrap(), [100, 200, 800, 600]);
    assert_eq!(area("-5,0 10x20").unwrap(), [-5, 0, 10, 20]);
    assert!(area("100,200 800").is_err());
    assert!(area("1,2 0x5").is_err());
}
