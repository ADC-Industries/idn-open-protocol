//! A channel for the musicians' ears only (§M.32): in the IEM flow, in none of the buses
//! (so in no matrix mix either), whatever its sends say.

use super::*;

#[test]
fn an_iem_only_channel_reaches_the_iem_flow_alone() {
    let mut d = Desk::new(2);
    let mut s = plain(&d);
    // Channel 2 into everything: main, aux 1, group 1, FX 1, the stream bus, the IEM flow;
    // matrix 1 takes main, aux 1 and group 1.
    let on = SendTo {
        on: true,
        level: 0.0,
        ..Default::default()
    };
    let c = &mut s.channels[1];
    (c.main, c.iem, c.pan) = (true, true, 0.0);
    c.groups[0] = true;
    c.sends[0] = on.clone();
    c.fx_sends[0] = on.clone();
    c.stream = on.clone();
    for j in [0, 1, 1 + AUX] {
        s.matrix[0].sources[j] = on.clone();
    }
    d.set(s.clone(), false);
    let input = |b: usize| vec![vec![0.0; BLOCK], sine(500.0, 0.5, b * BLOCK)];
    let buses = [
        0,
        1,
        2,
        3,
        group_out(0),
        group_out(0) + 1,
        matrix_out(0),
        matrix_out(0) + 1,
        fx_out(0),
        fx_out(0) + 1,
        STREAM,
        STREAM + 1,
    ];
    let heard_in_flow = |d: &Desk| {
        let mut tap = Vec::new();
        let ids = d.iem_tap(&mut tap);
        let at = ids
            .iter()
            .position(|&i| i == 1)
            .expect("channel 2 in the flow");
        peak(&tap[at])
    };
    // Unmarked: heard on every one of them.
    let out = run(&mut d, 50, input);
    for o in buses {
        assert!(peak(&out[o]) > 0.05, "bus channel {o}: {}", peak(&out[o]));
    }
    assert!(heard_in_flow(&d) > 0.3);
    // For the ears only: silent on all of them (faded out), still in the flow.
    s.channels[1].iem_only = true;
    d.set(s, false);
    let out = run(&mut d, 50, input);
    for o in buses {
        assert!(peak(&out[o]) < 1e-6, "bus channel {o}: {}", peak(&out[o]));
    }
    assert!(heard_in_flow(&d) > 0.3, "in the IEM flow");
}
