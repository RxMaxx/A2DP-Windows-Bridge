//! The cases of BlueCaster's window ([`crate::window`]).

use super::{Needs, Suite};
use crate::args::Options;
use crate::case::{Case, Steps};
use crate::window::WindowCase;

pub fn suite(options: &Options) -> Suite {
    let skip = if cfg!(windows) {
        Some("the window would open on this PC's desktop")
    } else if options.window.is_none() {
        Some("needs --window")
    } else {
        None
    };
    let case = |name: &'static str, case| Case { name, folder: name.to_string(), skip, steps: Steps::Window(case) };
    Suite {
        name: "window",
        title: "window cases",
        one_at_a_time: true,
        needs: Needs { controllers: skip.is_none(), headset: skip.is_none(), ..Needs::default() },
        cases: vec![
            case("window-beside-core", WindowCase::BesideCore),
            case("window-starts-core", WindowCase::StartsCore),
            case("window-picture", WindowCase::Picture),
        ],
    }
}
