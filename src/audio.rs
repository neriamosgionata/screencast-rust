//! System audio routing for casting via PipeWire/PulseAudio's `pactl` CLI.
//!
//! Casting creates a temporary null sink, makes it the default sink, moves
//! existing playback streams to it, and captures its monitor source. On stop
//! the previous default sink is restored, streams still routed to our sink
//! are moved back, and the temporary module is unloaded.

use std::time::Duration;

use tokio::process::Command;
use tracing::{debug, info, warn};

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("pactl command failed ({args}): {detail}")]
    Command { args: String, detail: String },
    #[error("pactl is not installed or not in PATH")]
    PactlMissing,
    #[error("pactl timed out ({0})")]
    Timeout(String),
}

const PACTL_TIMEOUT: Duration = Duration::from_secs(5);

async fn run_pactl(args: &[&str]) -> Result<String, AudioError> {
    let joined = args.join(" ");
    let mut cmd = Command::new("pactl");
    cmd.args(args);
    cmd.stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(PACTL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| AudioError::Timeout(joined.clone()))?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AudioError::PactlMissing
            } else {
                AudioError::Command {
                    args: joined.clone(),
                    detail: e.to_string(),
                }
            }
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(AudioError::Command {
            args: joined,
            detail: if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            },
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub struct AudioRouting {
    sink_name: String,
    module_id: Option<String>,
    previous_default: Option<String>,
    active: bool,
}

/// Name of the current default sink (e.g. alsa_output.pci-...analog-stereo).
pub async fn default_sink() -> Result<String, AudioError> {
    let s = run_pactl(&["get-default-sink"]).await?;
    if s.trim().is_empty() {
        return Err(AudioError::Command {
            args: "get-default-sink".into(),
            detail: "server returned an empty default sink name".into(),
        });
    }
    Ok(s.trim().to_string())
}

impl AudioRouting {
    /// Preflight check: make sure pactl can talk to the sound server.
    pub async fn check() -> Result<(), AudioError> {
        run_pactl(&["info"]).await.map(|_| ())
    }

    /// Create and activate the temporary null sink. Returns a routing guard
    /// whose monitor device is available via [`monitor_device`].
    pub async fn start() -> Result<Self, AudioError> {
        let previous_default = match run_pactl(&["get-default-sink"]).await {
            Ok(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Ok(_) => None,
            Err(e) => {
                debug!("could not query default sink before cast: {e}");
                None
            }
        };
        let sink_name = format!("screenshare_cast_{}", std::process::id());
        let module_arg = format!(
            "sink_name={sink_name} rate=48000 sink_properties=device.description=Screenshare_Cast"
        );
        let module_id = match run_pactl(&["load-module", "module-null-sink", &module_arg]).await {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        let mut routing = AudioRouting {
            sink_name,
            module_id: Some(module_id),
            previous_default,
            active: true,
        };
        match routing.activate().await {
            Ok(()) => {
                info!(
                    sink = %routing.sink_name,
                    previous_default = ?routing.previous_default,
                    "audio routed to temporary cast sink"
                );
                Ok(routing)
            }
            Err(e) => {
                routing.stop().await;
                Err(e)
            }
        }
    }

    async fn activate(&mut self) -> Result<(), AudioError> {
        run_pactl(&["set-default-sink", &self.sink_name]).await?;
        // Move playback streams that are already running so an ongoing film
        // immediately plays its audio through the TV.
        if let Ok(inputs) = run_pactl(&["list", "short", "sink-inputs"]).await {
            for line in inputs.lines() {
                let Some(id) = line.split_whitespace().next() else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                if let Err(e) = run_pactl(&["move-sink-input", id, &self.sink_name]).await {
                    debug!("could not move sink input {id}: {e}");
                }
            }
        }
        Ok(())
    }

    /// PulseAudio source device name for the cast sink's monitor.
    pub fn monitor_device(&self) -> String {
        format!("{}.monitor", self.sink_name)
    }

    /// Find the sink index of our temporary sink.
    async fn our_sink_index(&self) -> Option<String> {
        let out = run_pactl(&["list", "short", "sinks"]).await.ok()?;
        for line in out.lines() {
            let mut fields = line.split('\t');
            let idx = fields.next()?;
            let name = fields.next()?;
            if name == self.sink_name {
                return Some(idx.to_string());
            }
        }
        None
    }

    /// Restore the previous default sink and unload the temporary module.
    /// Idempotent and best-effort: logs failures rather than propagating
    /// them, since teardown must continue even if one step fails.
    pub async fn stop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;

        if let Some(old) = self.previous_default.clone() {
            // Move any streams still routed to our sink back to the previous
            // default sink before removing the sink.
            if let Some(our_idx) = self.our_sink_index().await {
                if let Ok(inputs) = run_pactl(&["list", "short", "sink-inputs"]).await {
                    for line in inputs.lines() {
                        let mut fields = line.split('\t');
                        let Some(id) = fields.next() else { continue };
                        let Some(sink_idx) = fields.next() else { continue };
                        if sink_idx == our_idx {
                            if let Err(e) = run_pactl(&["move-sink-input", id, &old]).await {
                                debug!("could not restore sink input {id}: {e}");
                            }
                        }
                    }
                }
            }
            if let Err(e) = run_pactl(&["set-default-sink", &old]).await {
                warn!("could not restore previous default sink '{old}': {e}");
            } else {
                debug!("restored default sink '{old}'");
            }
        }
        if let Some(module_id) = self.module_id.take() {
            match run_pactl(&["unload-module", &module_id]).await {
                Ok(_) => debug!("unloaded cast audio sink module {module_id}"),
                Err(e) => warn!("could not unload cast audio sink module {module_id}: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_device_name_is_sink_plus_monitor() {
        let r = AudioRouting {
            sink_name: "screenshare_cast_1234".into(),
            module_id: None,
            previous_default: None,
            active: false,
        };
        assert_eq!(r.monitor_device(), "screenshare_cast_1234.monitor");
    }

    #[tokio::test]
    async fn check_reaches_sound_server() {
        // The target machine runs PipeWire with pipewire-pulse; this should
        // succeed when a sound server is available.
        AudioRouting::check().await.expect("pactl info should work");
    }
}
