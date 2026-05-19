//! CLI arguments + resolved configuration for one `clip` invocation.

use clap::{Parser, ValueEnum};
use std::path::PathBuf;

use crate::filename::expand_tilde;

#[derive(Parser, Debug, Clone)]
#[command(name = "clip", version, about = "Linux screencast recorder for Wayland + NVIDIA")]
pub struct Cli {
    /// Directory to drop recordings into. `~` is expanded against $HOME.
    #[arg(long, default_value = "~/recordings")]
    pub output_dir: String,

    /// PipeWire source name for the mic (as listed by `pactl list short sources`).
    /// If omitted, the wireplumber default source is used.
    #[arg(long)]
    pub mic: Option<String>,

    /// Video codec. NVENC variants all run on this box.
    #[arg(long, value_enum, default_value_t = Codec::H264)]
    pub codec: Codec,

    /// Hotkey to toggle recording, as an evdev key name. Default: F8.
    #[arg(long, default_value = "F8")]
    pub hotkey: String,

    /// Encoder bitrate in kbps for video.
    #[arg(long, default_value_t = 12_000)]
    pub bitrate_kbps: u32,

    /// Disable recording (dry-run for portal/PipeWire negotiation testing).
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub fn nvenc_name(self) -> &'static str {
        match self {
            Codec::H264 => "h264_nvenc",
            Codec::Hevc => "hevc_nvenc",
            Codec::Av1 => "av1_nvenc",
        }
    }
}

/// Resolved configuration with paths/values normalized.
#[derive(Debug, Clone)]
pub struct Config {
    pub output_dir: PathBuf,
    pub mic: Option<String>,
    pub codec: Codec,
    pub hotkey: String,
    pub bitrate_kbps: u32,
    pub dry_run: bool,
}

impl Config {
    pub fn from_cli(cli: Cli) -> Self {
        Self {
            output_dir: expand_tilde(&cli.output_dir),
            mic: cli.mic,
            codec: cli.codec,
            hotkey: cli.hotkey,
            bitrate_kbps: cli.bitrate_kbps,
            dry_run: cli.dry_run,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn defaults_round_trip() {
        let cli = Cli::parse_from(["clip"]);
        assert_eq!(cli.output_dir, "~/recordings");
        assert_eq!(cli.codec, Codec::H264);
        assert_eq!(cli.hotkey, "F8");
        assert_eq!(cli.bitrate_kbps, 12_000);
        assert_eq!(cli.mic, None);
        assert!(!cli.dry_run);
    }

    #[test]
    fn output_dir_can_be_overridden() {
        let cli = Cli::parse_from(["clip", "--output-dir", "/tmp/foo"]);
        let cfg = Config::from_cli(cli);
        assert_eq!(cfg.output_dir, PathBuf::from("/tmp/foo"));
    }

    #[test]
    fn tilde_expansion_via_config() {
        unsafe {
            std::env::set_var("HOME", "/home/curious");
        }
        let cli = Cli::parse_from(["clip", "--output-dir", "~/clip-out"]);
        let cfg = Config::from_cli(cli);
        assert_eq!(cfg.output_dir, PathBuf::from("/home/curious/clip-out"));
    }

    #[test]
    fn codec_to_nvenc_name() {
        assert_eq!(Codec::H264.nvenc_name(), "h264_nvenc");
        assert_eq!(Codec::Hevc.nvenc_name(), "hevc_nvenc");
        assert_eq!(Codec::Av1.nvenc_name(), "av1_nvenc");
    }

    #[test]
    fn mic_arg_parsed() {
        let cli = Cli::parse_from(["clip", "--mic", "alsa_input.usb-EMEET_SmartCam"]);
        assert_eq!(cli.mic.as_deref(), Some("alsa_input.usb-EMEET_SmartCam"));
    }

    #[test]
    fn codec_arg_parsed() {
        let cli = Cli::parse_from(["clip", "--codec", "av1"]);
        assert_eq!(cli.codec, Codec::Av1);
    }
}
