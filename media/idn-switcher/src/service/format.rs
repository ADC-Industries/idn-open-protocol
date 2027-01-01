//! The program format changed from the API (a "runtime format", not while live):
//! kept in the service's folder for the next start, and, run by the IDN Node, the switcher
//! started again at once with it (the engine's format is set at its start). Its scenes,
//! setups, shows and settings are saved as they change, so they come back; what is on
//! program and preview is handed on to that one start.

use super::*;

/// The format kept for the next start.
pub(super) const FORMAT_FILE: &str = "format.json";

/// How long the streams and recordings get to finish before a restart for a new format
/// (as at the program's end).
#[cfg(feature = "ffmpeg")]
const RESTART_CLOSE_WAIT: Duration = Duration::from_secs(5);

/// The format kept in `dir` for the next start: (width, height, frame rate, as asked).
pub fn saved_format(dir: &std::path::Path) -> Option<(usize, usize, (u32, u32), String)> {
    format_of(&super::store::load_state(&dir.join(FORMAT_FILE))?)
}

/// The format in `v`, the file.
fn format_of(v: &Value) -> Option<(usize, usize, (u32, u32), String)> {
    let f = v["format"].as_str()?.to_owned();
    let (w, h, fps) = parse_format(&f)?;
    Some((w, h, fps, f))
}

impl Service {
    /// `format {format}` (`1080p30`, `1080p60`, `2160p30`, `WxH@FPS`): refused while
    /// anything streams or records; kept, and under the IDN Node the switcher starts again
    /// with it at once (`{"restart": true}`); run by hand, from its next start
    /// (`{"restart_needed": true}`, the state's `format_next`).
    pub(super) fn set_format(&self, v: &Value) -> Result<Value, String> {
        let f = v["format"]
            .as_str()
            .map(str::trim)
            .ok_or("format: 1080p30, 1080p60, 2160p30, 2160p60 or WxH@FPS")?;
        let (w, h, fps) =
            parse_format(f).ok_or("format: 1080p30, 1080p60, 2160p30, 2160p60 or WxH@FPS")?;
        if self
            .streams
            .state()
            .as_array()
            // (A recording that failed is listed until it is removed: it is over.)
            .is_some_and(|a| a.iter().any(|d| d["state"] != "failed"))
        {
            return Err("not while it streams or records: stop them first".into());
        }
        self.store
            .saving()
            .write_bytes(FORMAT_FILE, json!({ "format": f }).to_string().as_bytes())
            .map_err(|e| format!("saving the format: {e}"))?;
        let same = self.sw.program_format() == (w, h, fps);
        if same {
            return Ok(json!({ "restart": false }));
        }
        self.show_version
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // (Only the switcher's own program: a program that hosts the service, with the
        // variable from its own parent, was ended.)
        let own = self.own_program.load(std::sync::atomic::Ordering::Relaxed);
        if own && idn_common::switches::on("IDN_SUPERVISED") {
            idn_open_protocol::log::log(&format!(
                "switcher: the format is now {f}: starting again"
            ));
            // Streams and recordings started since the check above (another client, a cue),
            // the inputs' own and the mixes' too, are finished, not cut off by the exit.
            #[cfg(feature = "ffmpeg")]
            let streams = self.streams.clone();
            let (sw, back) = (self.sw.clone(), self.back.clone());
            self.save_program();
            // (After the answer has gone.)
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                back.end_running();
                #[cfg(feature = "ffmpeg")]
                streams.close(RESTART_CLOSE_WAIT);
                // (Last: what is on air as it leaves.)
                let on_air = super::kept_program::on_air(&sw.state_to_keep());
                back.hand_on_air(on_air);
                idn_common::log::exit(idn_common::supervisor::AGAIN_NOW);
            });
            return Ok(json!({ "restart": true }));
        }
        Ok(json!({ "restart_needed": true }))
    }

    /// The format kept for the next start, when it isn't the one running.
    pub(super) fn format_next(&self) -> Option<String> {
        let saved = self
            .store
            .shown(FORMAT_FILE, |store| json!(store.value(FORMAT_FILE)));
        let (w, h, fps, f) = format_of(&saved)?;
        let same = self.sw.program_format() == (w, h, fps);
        (!same).then_some(f)
    }
}
