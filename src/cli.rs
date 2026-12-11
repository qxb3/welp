//! Command line: `welp daemon` runs, everything else talks to the running daemon.

use std::path::PathBuf;
use std::time::Duration;

use crate::daemon::{Backend, Daemon, DaemonConfig};
use crate::ipc;
use crate::timeline::Easing;
use crate::transition::{Builtin, DirectionSpec, OriginSpec, Plane, ShaderLibrary};

pub const HELP: &str = "\
welp — a fast, tiny Wayland wallpaper daemon with shader transitions

USAGE
  welp daemon [OPTIONS]            run the wallpaper daemon
  welp set <IMAGE> [OPTIONS]       change wallpaper (animates)
  welp list-transitions            list built-in and user shader transitions
  welp status                      show backend, outputs and current settings
  welp ping                        check that the daemon is alive
  welp stop                        shut the daemon down
  welp render <VIDEO> -o <OUT.wvid> [--scale 0..1] [--lossless]
                                   pre-render a video/gif to a lightweight
                                   tile-based .wvid loop (no decode at playback);
                                   --lossless stores every changed byte (larger)

DAEMON OPTIONS
  -b, --backend <auto|gl|vulkan|cpu>
                                   renderer (default: auto: GL, then CPU)
  -t, --transition <NAME>          default transition (default: fade)
  -d, --duration <MS>              default duration in ms (default: 800)
  -e, --easing <NAME>              default easing (default: in-out-cubic)
  -p, --plane <per-output|desktop> wallpaper layout (default: per-output)
  -g, --origin <WHERE>             radial origin (default: center)
      --direction <DIR>            travel direction for wipe/slide/blinds (default: right)
  -w, --wallpaper <IMAGE>          wallpaper to show at startup
  -v, --verbose                    log output events and renderer details

SET OPTIONS
  -o, --output <NAME>              target one output, repeatable (default: all)
  -t, --transition <NAME>          transition for this change
  -d, --duration <MS>              duration for this change
  -e, --easing <NAME>              easing for this change
  -p, --plane <per-output|desktop> wallpaper layout for this change
  -g, --origin <WHERE>             radial origin for this change
      --direction <DIR>            travel direction for this change

PLANES
  per-output   each monitor cover-crops the wallpaper to itself (default)
  desktop      the wallpaper is one picture over the whole desktop, so content
               moves across the bezel seamlessly (slide/zoom/custom shaders)
  transitions sweep the desktop in both planes, so a slide crosses the bezel and
  reaches every monitor at the same moment either way; only the image differs

ORIGINS (circle, ripple)
  center  top-left  top-right  bottom-left  bottom-right  random  cursor  X,Y
  transitions span the whole desktop, so a circle grows from one point and keeps
  going into the next monitor

TRANSITIONS
  fade  wipe  slide  circle  dissolve  ripple  zoom  blinds
  plus every *.frag file in $XDG_CONFIG_HOME/welp/shaders (GPU backend only)

EASINGS
  linear  in-quad  out-quad  in-out-quad  in-cubic  out-cubic  in-out-cubic
  in-sine  out-sine  in-out-sine  in-expo  out-expo  in-out-expo  out-back

EXAMPLES
  welp daemon --backend gl --transition wipe --duration 900
  welp set ~/pics/night.png --transition ripple --duration 1200 --origin cursor
  welp set ~/pics/a.png --output DP-1 --transition slide
  welp set ~/pics/b.png --plane desktop --transition slide --duration 1200
";

enum Action {
    Daemon(DaemonConfig),
    Send(String),
    ListTransitions,
    Render { input: PathBuf, output: PathBuf, scale: f32, lossless: bool },
    Help,
    Version,
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args) {
        Ok(Action::Help) => {
            print!("{HELP}");
            0
        }
        Ok(Action::Version) => {
            println!("welp {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(Action::Daemon(config)) => {
            let verbose = config.verbose;
            match Daemon::new(config) {
                Ok((daemon, queue)) => match daemon.run(queue) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("welp: {e}");
                        1
                    }
                },
                Err(e) => {
                    eprintln!("welp: {e}");
                    if !verbose {
                        eprintln!("welp: run `welp daemon --verbose` for details");
                    }
                    1
                }
            }
        }
        Ok(Action::Send(line)) => match ipc::call(&line) {
            Ok(reply) => report(reply),
            Err(e) => {
                eprintln!("welp: {e}");
                1
            }
        },
        Ok(Action::ListTransitions) => {
            list_transitions();
            0
        }
        Ok(Action::Render { input, output, scale, lossless }) => {
            match crate::anim::render(&input, &output, scale, lossless) {
                Ok(summary) => {
                    println!("{summary}");
                    0
                }
                Err(e) => {
                    eprintln!("welp: {e}");
                    1
                }
            }
        }
        Err(e) => {
            eprintln!("welp: {e}\n");
            eprint!("{HELP}");
            2
        }
    }
}

fn report(reply: String) -> i32 {
    if let Some(rest) = reply.strip_prefix("ok ") {
        println!("{rest}");
        0
    } else if reply == "ok" {
        0
    } else if let Some(rest) = reply.strip_prefix("err ") {
        eprintln!("welp: {rest}");
        1
    } else if reply.is_empty() {
        eprintln!("welp: the daemon closed the connection without answering");
        1
    } else {
        println!("{reply}");
        0
    }
}

fn list_transitions() {
    // Prefer the daemon's view (it knows which are usable on the active backend),
    // but work without one too.
    if let Ok(reply) = ipc::call("list") {
        if let Some(names) = reply.strip_prefix("ok ") {
            for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                println!("{name}");
            }
            return;
        }
    }
    let lib = ShaderLibrary::default();
    for name in Builtin::ALL.iter().map(|b| b.name().to_string()) {
        println!("{name}");
    }
    for name in lib.custom_names() {
        if Builtin::from_name(&name).is_none() {
            println!("{name}");
        }
    }
    if let Some(dir) = lib.dir() {
        if !dir.exists() {
            eprintln!("# drop custom shaders in {}", dir.display());
        }
    }
}

fn parse(args: &[String]) -> Result<Action, String> {
    let Some(command) = args.first() else {
        return Ok(Action::Help);
    };
    let rest = &args[1..];
    match command.as_str() {
        "daemon" | "run" => Ok(Action::Daemon(parse_daemon(rest)?)),
        "set" => parse_set(rest),
        "render" | "transcode" => parse_render(rest),
        "list-transitions" | "list" => Ok(Action::ListTransitions),
        "status" => Ok(Action::Send("status".into())),
        "ping" => Ok(Action::Send("ping".into())),
        "stop" | "quit" | "kill" => Ok(Action::Send("stop".into())),
        "-h" | "--help" | "help" => Ok(Action::Help),
        "-V" | "--version" | "version" => Ok(Action::Version),
        other => Err(format!("unknown command '{other}'")),
    }
}

fn parse_render(args: &[String]) -> Result<Action, String> {
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut scale: f32 = 1.0;
    let mut lossless = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--output" => {
                output = Some(PathBuf::from(value_at(args, &mut i)?));
            }
            "--scale" => {
                let raw = value_at(args, &mut i)?;
                scale = raw
                    .parse::<f32>()
                    .map_err(|_| format!("--scale '{raw}' is not a number"))?;
            }
            "--lossless" => {
                lossless = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{other}' for render"));
            }
            other => {
                if input.replace(PathBuf::from(other)).is_some() {
                    return Err("render takes exactly one input".into());
                }
                i += 1;
            }
        }
    }
    let input = input.ok_or_else(|| "render needs an input video/gif".to_string())?;
    let output = output.ok_or_else(|| "render needs -o <output.wvid>".to_string())?;
    Ok(Action::Render { input, output, scale, lossless })
}

fn parse_daemon(args: &[String]) -> Result<DaemonConfig, String> {
    let mut config = DaemonConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-b" | "--backend" => {
                let value = value_at(args, &mut i)?;
                config.backend = Backend::from_name(&value)
                    .ok_or_else(|| format!("unknown backend '{value}' (auto, gl, cpu)"))?;
            }
            "-t" | "--transition" => {
                config.transition = value_at(args, &mut i)?;
            }
            "-d" | "--duration" => {
                config.duration = Duration::from_millis(parse_ms(&value_at(args, &mut i)?)?);
            }
            "-e" | "--easing" => {
                let value = value_at(args, &mut i)?;
                config.easing =
                    Easing::from_name(&value).ok_or_else(|| format!("unknown easing '{value}'"))?;
            }
            "-p" | "--plane" => {
                let value = value_at(args, &mut i)?;
                config.plane = Plane::parse(&value)
                    .ok_or_else(|| format!("unknown plane '{value}' (use desktop or per-output)"))?;
            }
            "-g" | "--origin" => {
                config.origin = OriginSpec::parse(&value_at(args, &mut i)?)?;
            }
            "--direction" => {
                config.direction = DirectionSpec::parse(&value_at(args, &mut i)?)?;
            }
            "-w" | "--wallpaper" => {
                config.wallpaper = Some(PathBuf::from(value_at(args, &mut i)?));
            }
            "-v" | "--verbose" => {
                config.verbose = true;
                i += 1;
            }
            other => return Err(format!("unknown option '{other}' for daemon")),
        }
    }
    Ok(config)
}

fn parse_set(args: &[String]) -> Result<Action, String> {
    let mut image: Option<String> = None;
    let mut outputs: Vec<String> = Vec::new();
    let mut transition: Option<String> = None;
    let mut duration: Option<u64> = None;
    let mut easing: Option<Easing> = None;
    let mut plane: Option<Plane> = None;
    let mut origin: Option<OriginSpec> = None;
    let mut direction: Option<DirectionSpec> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--output" => outputs.push(value_at(args, &mut i)?),
            "-t" | "--transition" => transition = Some(value_at(args, &mut i)?),
            "-d" | "--duration" => {
                duration = Some(parse_ms(&value_at(args, &mut i)?)?);
            }
            "-e" | "--easing" => {
                let value = value_at(args, &mut i)?;
                easing =
                    Some(Easing::from_name(&value).ok_or_else(|| format!("unknown easing '{value}'"))?);
            }
            "-p" | "--plane" => {
                let value = value_at(args, &mut i)?;
                plane = Some(
                    Plane::parse(&value)
                        .ok_or_else(|| format!("unknown plane '{value}' (use desktop or per-output)"))?,
                );
            }
            "-g" | "--origin" => {
                origin = Some(OriginSpec::parse(&value_at(args, &mut i)?)?);
            }
            "--direction" => {
                direction = Some(DirectionSpec::parse(&value_at(args, &mut i)?)?);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{other}' for set"))
            }
            other => {
                if image.replace(other.to_string()).is_some() {
                    return Err("set takes exactly one image".into());
                }
                i += 1;
            }
        }
    }

    let Some(image) = image else {
        return Err("set needs an image path".into());
    };
    let path = PathBuf::from(&image);
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !canonical.is_file() {
        return Err(format!("{} is not a file", canonical.display()));
    }

    let mut line = format!("set path={}", ipc::encode(&canonical.to_string_lossy()));
    for output in &outputs {
        line.push_str(&format!(" output={}", ipc::encode(output)));
    }
    if let Some(t) = transition {
        line.push_str(&format!(" transition={}", ipc::encode(&t)));
    }
    if let Some(ms) = duration {
        line.push_str(&format!(" duration={ms}"));
    }
    if let Some(e) = easing {
        line.push_str(&format!(" easing={}", e.name()));
    }
    if let Some(p) = plane {
        line.push_str(&format!(" plane={}", p.name()));
    }
    if let Some(o) = origin {
        line.push_str(&format!(" origin={}", ipc::encode(&o.name())));
    }
    if let Some(d) = direction {
        line.push_str(&format!(" direction={}", ipc::encode(&d.name())));
    }
    Ok(Action::Send(line))
}

fn value_at(args: &[String], i: &mut usize) -> Result<String, String> {
    let value = args.get(*i + 1).ok_or_else(|| {
        format!(
            "option '{}' needs a value",
            args.get(*i).map(String::as_str).unwrap_or("")
        )
    })?;
    *i += 2;
    Ok(value.clone())
}

fn parse_ms(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map(|ms| ms.min(60_000))
        .map_err(|_| format!("'{raw}' is not a number of milliseconds"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn bare_invocation_shows_help() {
        assert!(matches!(parse(&[]).unwrap(), Action::Help));
        assert!(matches!(parse(&args("--help")).unwrap(), Action::Help));
    }

    #[test]
    fn daemon_flags_are_parsed() {
        let action = parse(&args(
            "daemon --backend cpu --transition wipe --duration 1200 --easing out-back -v",
        ))
        .unwrap();
        let Action::Daemon(cfg) = action else { panic!("not daemon") };
        assert_eq!(cfg.backend, Backend::Cpu);
        assert_eq!(cfg.transition, "wipe");
        assert_eq!(cfg.duration, Duration::from_millis(1200));
        assert_eq!(cfg.easing, Easing::OutBack);
        assert!(cfg.verbose);
    }

    #[test]
    fn daemon_accepts_every_backend() {
        for name in ["auto", "gl", "vulkan", "cpu"] {
            match parse(&args(&format!("daemon --backend {name}"))).expect(name) {
                Action::Daemon(cfg) => {
                    assert_eq!(cfg.backend, Backend::from_name(name).unwrap())
                }
                _ => panic!("{name} did not parse as a daemon config"),
            }
        }
    }

    #[test]
    fn daemon_rejects_bad_values() {
        assert!(parse(&args("daemon --backend d3d11")).is_err());
        assert!(parse(&args("daemon --duration soon")).is_err());
        assert!(parse(&args("daemon --easing wobbly")).is_err());
        assert!(parse(&args("daemon --transition")).is_err());
    }

    #[test]
    fn set_builds_a_request_line() {
        let dir = std::env::temp_dir().join("welp-cli-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("wall paper.png");
        std::fs::write(&file, b"not really a png").unwrap();

        // A shell passes the whole path as one argument, spaces included.
        let argv = vec![
            "set".to_string(),
            file.display().to_string(),
            "--transition".to_string(),
            "ripple".to_string(),
            "--duration".to_string(),
            "500".to_string(),
            "-o".to_string(),
            "DP-1".to_string(),
            "-o".to_string(),
            "HDMI-A-1".to_string(),
        ];
        let action = parse(&argv).unwrap();
        let Action::Send(request) = action else { panic!("not a request") };
        let parsed = ipc::Request::parse(&request).unwrap();
        assert_eq!(parsed.command, "set");
        assert_eq!(parsed.param("transition"), Some("ripple"));
        assert_eq!(parsed.param("duration"), Some("500"));
        assert_eq!(parsed.all("output"), vec!["DP-1", "HDMI-A-1"]);
        assert_eq!(
            parsed.param("path"),
            Some(file.canonicalize().unwrap().to_string_lossy().as_ref())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_requires_an_existing_image() {
        assert!(parse(&args("set /does/not/exist.png")).is_err());
        assert!(parse(&args("set")).is_err());
    }

    #[test]
    fn single_word_commands_work() {
        assert!(matches!(parse(&args("status")).unwrap(), Action::Send(_)));
        assert!(matches!(parse(&args("list-transitions")).unwrap(), Action::ListTransitions));
        assert!(parse(&args("bogus")).is_err());
    }

    #[test]
    fn render_command_parses() {
        let a = parse(&args("render /tmp/in.mp4 -o /tmp/out.wvid --scale 0.5 --lossless")).unwrap();
        match a {
            Action::Render { input, output, scale, lossless } => {
                assert_eq!(input, PathBuf::from("/tmp/in.mp4"));
                assert_eq!(output, PathBuf::from("/tmp/out.wvid"));
                assert_eq!(scale, 0.5);
                assert!(lossless);
            }
            _ => panic!("not a render action"),
        }
        assert!(parse(&args("render /tmp/in.mp4")).is_err());
        assert!(parse(&args("render --bogus x -o y")).is_err());
    }

    #[test]
    fn duration_is_capped() {
        assert_eq!(parse_ms("999999").unwrap(), 60_000);
        assert_eq!(parse_ms("800").unwrap(), 800);
    }
}
