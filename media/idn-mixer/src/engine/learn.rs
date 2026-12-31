//! A strip's room learned for its low-delay noise suppression (`denoise_learn`): what is
//! heard between a start and a stop is the noise, kept with the strip's settings
//! (`denoise_print`).

use super::typed::LearnStep;
use super::*;
use crate::desk::{LearnRoom, LearnStrip, NoisePrint, named_bus};
use serde::Deserialize as _;

impl Console {
    /// `denoise_learn {channel | bus | group | matrix | fx, step}`: the strip named as the
    /// `insert` command names it.
    pub(super) fn denoise_learn(&self, v: &Value) -> Result<(), String> {
        let strip = match v["channel"].as_u64() {
            Some(n) => LearnStrip::Channel((n as usize).checked_sub(1).ok_or("no such channel")?),
            None => LearnStrip::Bus(named_bus(v)?),
        };
        let step = LearnStep::deserialize(&v["step"]).map_err(|e| format!("step: {e}"))?;
        self.learn_room(strip, step)
    }

    /// Starts learning the room on `strip`, stops with what was heard kept in its settings,
    /// or takes away what it learned (and stops, if it was learning). Learning goes on when
    /// a stop is refused for having heard too little.
    pub fn learn_room(&self, strip: LearnStrip, step: LearnStep) -> Result<(), String> {
        let sh = &self.shared;
        match step {
            LearnStep::Start => {
                if sh.clock_beat.started() && !sh.clock_beat.alive(Duration::from_secs(1)) {
                    return Err("noise learning: the desk's clock isn't running".into());
                }
                let start = Ask::LearnStart {
                    strip,
                    told: Ok(()),
                };
                if let Ask::LearnStart { told, .. } = asks::ask(sh, start)? {
                    told?;
                }
                self.changed();
                Ok(())
            }
            LearnStep::Stop => {
                // (Kept: the desk gives it once, and the change may be made once more.)
                let mut learned = None;
                self.edit(false, |s| {
                    let to = print_of(s, strip)?;
                    if learned.is_none() {
                        let stop = Ask::LearnStop {
                            strip,
                            room: LearnRoom::new(sh.rate),
                            told: Ok(()),
                        };
                        if let Ask::LearnStop { room, told, .. } = asks::ask(sh, stop)? {
                            told?;
                            learned = Some(room.print());
                        }
                    }
                    if let Some(print) = &learned {
                        to.clone_from(print);
                    }
                    Ok(())
                })
            }
            LearnStep::Clear => self.edit(false, |s| {
                *print_of(s, strip)? = NoisePrint::default();
                asks::put(sh, || Ask::LearnCancel(strip));
                Ok(())
            }),
        }
    }
}

/// Where `strip`'s print is kept in `s` (a linked pair's: its first channel).
fn print_of(s: &mut Settings, strip: LearnStrip) -> Result<&mut NoisePrint, String> {
    match strip {
        LearnStrip::Channel(i) => {
            let lead = s.lead_of(i);
            let c = s.channels.get_mut(lead).ok_or("no such channel")?;
            Ok(&mut c.denoise_print)
        }
        LearnStrip::Bus(k) => Ok(&mut s.bus_mut(k).ok_or("no such bus")?.denoise_print),
    }
}

/// `learned` and `learning` put in each channel's and bus's entry of the state's `strips`
/// (`learning`: one for each, in that order).
pub(super) fn describe(v: &mut Value, s: &Settings, learning: &[bool]) {
    let n = s.channels.len();
    let strips = v["strips"].as_array_mut().into_iter().flatten();
    for (i, (strip, &now)) in strips.zip(learning).enumerate() {
        let print = if i < n {
            Some(&s.channels[s.lead_of(i)].denoise_print)
        } else {
            s.bus(i - n).map(|b| &b.denoise_print)
        };
        strip["learned"] = json!(print.is_some_and(|p| p.0.is_some()));
        strip["learning"] = json!(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::code::Code;
    use idn_web::engine::Engine as _;

    /// Learning is refused where it can't be done, as not now (409 `conflict`); a strip that
    /// isn't there and a wrong step as what they are. The state says which strips learn.
    #[test]
    fn learning_is_refused_where_it_cant_be_done() {
        let c = Console::start(ConsoleConfig {
            name: "Learn refusals".into(),
            channels: 2,
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let who = idn_web::Who::host("test");
        let run = |body: Value| c.run_for(&who, "denoise_learn", &body);
        let refused = |body: Value, code: Code| {
            let e = run(body.clone()).unwrap_err();
            assert_eq!(e.code, code, "{body}: {}", e.why);
        };
        let of = |c: &Console, key: &str| {
            let st = c.state();
            let strips = st["strips"].as_array().unwrap().clone();
            strips.iter().find(|s| s["kind"] == "stream").unwrap()[key].clone()
        };
        let stream = |step: &str| json!({"bus": "stream", "step": step});
        // Off, then of the other kind.
        refused(stream("start"), Code::Conflict);
        c.command("bus", &json!({"bus": "stream", "denoise": true}))
            .unwrap();
        refused(stream("start"), Code::Conflict);
        c.command(
            "bus",
            &json!({"bus": "stream", "denoise_kind": "low_delay"}),
        )
        .unwrap();
        refused(stream("stop"), Code::Conflict);
        assert_eq!(of(&c, "learning"), false);
        run(stream("start")).unwrap();
        assert_eq!(of(&c, "learning"), true);
        // Nothing heard: refused, and it goes on until it is given up.
        refused(stream("stop"), Code::Conflict);
        assert_eq!(of(&c, "learning"), true);
        run(stream("clear")).unwrap();
        assert_eq!(of(&c, "learning"), false);
        assert_eq!(of(&c, "learned"), false);
        refused(json!({"channel": 9, "step": "start"}), Code::NotFound);
        refused(json!({"channel": 1, "step": "pause"}), Code::BadRequest);
        refused(json!({"step": "start"}), Code::BadRequest);
    }
}
