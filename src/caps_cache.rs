//! Persistent cache of each TV's WFD M3 capabilities.
//!
//! The resolution popup must only offer modes the TV actually advertised.
//! We save the raw `wfd_video_formats` / `wfd_audio_codecs` values from every
//! real M3 exchange, keyed by the TV's Wi-Fi Direct MAC address. On the next
//! cast to the same TV the popup can be shown immediately using that TV's
//! real capabilities; the live M3 exchange still re-validates and refreshes
//! the cache on every connection.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::wfd::params::SinkParams;

#[derive(Debug, Serialize, Deserialize, Default)]
struct CacheFile {
    tvs: BTreeMap<String, CachedTv>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct CachedTv {
    video_formats: String,
    audio_codecs: String,
    #[serde(default)]
    idr_request: bool,
}

fn cache_key(hw_address: &str) -> String {
    hw_address.trim().to_ascii_uppercase()
}

fn cache_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("XDG_CACHE_HOME") {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir).join("screenshare").join("tv_caps.json"));
        }
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| {
            PathBuf::from(h)
                .join(".cache")
                .join("screenshare")
                .join("tv_caps.json")
        })
}

fn read_cache() -> CacheFile {
    let Some(path) = cache_path() else {
        return CacheFile::default();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return CacheFile::default();
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        warn!("ignoring corrupt TV capability cache {}: {e}", path.display());
        CacheFile::default()
    })
}

/// Load the last known M3 capability set for the TV with this Wi-Fi Direct
/// MAC address.
pub fn load(hw_address: &str) -> Option<SinkParams> {
    let file = read_cache();
    let entry = file.tvs.get(&cache_key(hw_address))?;
    match SinkParams::from_raw_capabilities(
        &entry.video_formats,
        &entry.audio_codecs,
        entry.idr_request,
    ) {
        Ok(params) if !params.supported_modes().is_empty() => Some(params),
        Ok(_) => None,
        Err(e) => {
            debug!("ignoring invalid cached TV capabilities for {hw_address}: {e}");
            None
        }
    }
}

/// Save the M3 capability set for this TV (no-op if unchanged or if the raw
/// values are missing). Written atomically via a temp file + rename.
pub fn save(hw_address: &str, params: &SinkParams) {
    if params.raw_video_formats.is_empty() || params.raw_audio_codecs.is_empty() {
        return;
    }
    let Some(path) = cache_path() else {
        return;
    };
    let key = cache_key(hw_address);
    let mut file = read_cache();
    let entry = CachedTv {
        video_formats: params.raw_video_formats.clone(),
        audio_codecs: params.raw_audio_codecs.clone(),
        idr_request: params.idr_request_capability,
    };
    if let Some(existing) = file.tvs.get(&key) {
        if existing.video_formats == entry.video_formats
            && existing.audio_codecs == entry.audio_codecs
            && existing.idr_request == entry.idr_request
        {
            return;
        }
    }
    file.tvs.insert(key, entry);
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(e) = fs::create_dir_all(parent) {
        debug!("could not create TV caps cache dir {}: {e}", parent.display());
        return;
    }
    let Ok(json) = serde_json::to_string_pretty(&file) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = fs::write(&tmp, json) {
        debug!("could not write TV caps cache temp file: {e}");
        return;
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        debug!("could not replace TV caps cache {}: {e}", path.display());
        let _ = fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_is_normalized() {
        assert_eq!(cache_key(" 2a:7b:11:05:fc:74 "), "2A:7B:11:05:FC:74");
    }

    #[test]
    fn cached_params_parse_and_select() {
        let body = "wfd_client_rtp_ports: RTP/AVP/UDP;unicast 40000 0 mode=play\r\n\
wfd_video_formats: 28 00 01 02 000000C0 00000000 00000000 00 0000 0000 00 none none\r\n\
wfd_audio_codecs: AAC 00000001 00\r\n";
        let params = SinkParams::parse(body).unwrap();
        let cached = SinkParams::from_raw_capabilities(
            &params.raw_video_formats,
            &params.raw_audio_codecs,
            params.idr_request_capability,
        )
        .unwrap();
        let modes = cached.supported_modes();
        assert!(modes.contains(&crate::wfd::params::Mode::P720_60));
        assert!(modes.contains(&crate::wfd::params::Mode::P1080_30));
        assert!(!modes.contains(&crate::wfd::params::Mode::P1080_60));
    }
}
