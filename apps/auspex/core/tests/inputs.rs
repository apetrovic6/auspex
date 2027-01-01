//! `:inputs` through the core: asked only when told, without act mode, and cancelled with its
//! view. Requests are resolved by hand.

mod support;

use auspex_core::{Event, InputsRead, InputsState, Mode};
use auspex_domain::inputs::Inputs;
use support::*;

const FLEET: &str = r#"{"terra": {"deploy": {"targetHost": "root@192.168.1.10"}}}"#;

fn started() -> Shell {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), FLEET);
    shell
}

fn state(shell: &Shell) -> Option<InputsState> {
    shell.view().inputs.map(|v| v.state)
}

fn read(now: i64) -> InputsRead {
    InputsRead {
        inputs: Inputs::default(),
        now,
    }
}

#[test]
fn asked_only_when_told_in_observe_mode_and_r_reads_again() {
    let mut shell = started();
    assert_eq!(shell.view().mode, Mode::Observe);
    assert!(shell.inputs.is_empty() && shell.view().inputs.is_none());
    shell.send(Event::Inputs);
    assert_eq!(state(&shell), Some(InputsState::Loading));
    let mut first = shell.inputs.remove(0);
    assert_eq!(first.operation.flake, bare_config().flake);
    shell.resolve(&mut first, Ok(read(7)));
    assert_eq!(state(&shell), Some(InputsState::Read(read(7))));
    // Answered: nothing is left to cancel.
    shell.cancels.clear();
    shell.send(Event::Inputs);
    assert_eq!(state(&shell), Some(InputsState::Loading));
    assert_eq!(shell.cancels.len(), 0);
    let mut second = shell.inputs.remove(0);
    shell.resolve(&mut second, Err("no lock".to_owned()));
    assert_eq!(
        state(&shell),
        Some(InputsState::Failed("no lock".to_owned()))
    );
}

#[test]
fn closing_asking_again_and_a_refresh_cancel_the_read_and_a_late_answer_is_dropped() {
    let mut shell = started();
    for close in [Event::InputsClose, Event::Inputs, Event::Refresh] {
        shell.send(Event::Inputs);
        let mut asked = shell.inputs.pop().unwrap();
        shell.inputs.clear();
        shell.cancels.clear();
        let reads_again = matches!(close, Event::Inputs);
        shell.send(close);
        assert!(shell.cancels.contains(&asked.operation.id));
        shell.resolve(&mut asked, Ok(read(1)));
        assert_eq!(state(&shell), reads_again.then_some(InputsState::Loading),);
    }
}
