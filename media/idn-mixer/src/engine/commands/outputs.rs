//! The desk outputs' commands: what each carries, and its delay.

use super::*;

impl Console {
    /// `output` on desk output `o`: its source and/or its delay.
    pub(super) fn command_output(&self, o: usize, v: &Value) -> Result<(), String> {
        if v.get("source").is_none() && v.get("delay").is_none() {
            return Err("output: a source and/or a delay (ms)".into());
        }
        // The source checked before the delay is set: a refused one changes
        // nothing (the delay stayed, with an error).
        let src = match v.get("source") {
            Some(src) => {
                let src = src.as_str().ok_or("source: text")?;
                self.output_source_ok(src)?;
                Some(src)
            }
            None => None,
        };
        if let Some(d) = v.get("delay") {
            self.output_delay(o, d.as_f64().ok_or("delay: ms")?)?;
        }
        match src {
            Some(src) => self.patch_output(o, src),
            None => Ok(()),
        }
    }

    /// Sets desk output `o` (from 1) to carry `source` (`bus:J`, `pre:N`, `post:N`, `in:N`
    /// or `""`; §M.11).
    pub fn patch_output(&self, o: usize, source: &str) -> Result<(), String> {
        self.output_source_ok(source)?;
        self.edit(false, |s| {
            let count = s.outputs.len();
            let slot = s
                .outputs
                .get_mut(o.wrapping_sub(1))
                .ok_or(format!("outputs are 1 to {count}"))?;
            *slot = source.to_owned();
            Ok(())
        })
    }

    /// Desk output `o`'s delay, ms (§M.15; 0 to 500, as `desk {output_delay}`).
    pub fn output_delay(&self, o: usize, ms: f64) -> Result<(), String> {
        if !(0.0..=500.0).contains(&ms) {
            return Err("delay: 0 to 500 ms".into());
        }
        self.edit(false, |s| {
            let count = s.outputs.len();
            let d = s
                .output_delay
                .get_mut(o.wrapping_sub(1))
                .ok_or(format!("outputs are 1 to {count}"))?;
            *d = ms as f32;
            Ok(())
        })
    }

    /// [`output_source_ok`] for this desk's channels and inputs.
    fn output_source_ok(&self, source: &str) -> Result<(), String> {
        // (The desk's own input count: the configured one is clamped when the desk is
        // made.)
        let ((channels, _), (inputs, _)) = (self.shared.said.shape(), self.shared.said.io());
        output_source_ok(source, channels, inputs)
    }
}

/// A desk output's source as the output patch takes it, or why not.
fn output_source_ok(source: &str, channels: usize, inputs: usize) -> Result<(), String> {
    if source.is_empty() {
        return Ok(());
    }
    let parsed = source.split_once(':').and_then(|(k, n)| {
        matches!(
            k,
            "bus" | "pre" | "post" | "in" | "input" | "preeq" | "posteq"
        )
        .then_some(k)
        .zip(n.parse::<usize>().ok())
    });
    let Some((kind, n)) = parsed else {
        return Err(format!(
            "source {source:?}: bus:J, input:N, preeq:N, posteq:N, pre:N, post:N, in:N or empty"
        ));
    };
    // One that names nothing on this desk was taken and kept: a silent output.
    match kind {
        "bus" if n >= crate::desk::OUTPUTS => Err(format!(
            "source {source:?}: bus channels are bus:0 to bus:{}",
            crate::desk::OUTPUTS - 1
        )),
        "in" if !(1..=inputs).contains(&n) => {
            Err(format!("source {source:?}: desk inputs are 1 to {inputs}"))
        }
        "bus" | "in" => Ok(()),
        _ if !(1..=channels).contains(&n) => {
            Err(format!("source {source:?}: channels are 1 to {channels}"))
        }
        _ => Ok(()),
    }
}
