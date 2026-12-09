//! Key syntax, the action table and keymap resolution.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proptest::prelude::*;

use super::*;

fn k(s: &str) -> Key {
    Key::parse(s).unwrap_or_else(|e| panic!("{s:?}: {e}"))
}

fn ev(code: KeyCode, mods: KeyModifiers) -> Key {
    Key::from_event(&KeyEvent::new(code, mods))
}

/// A `[keys]` table from TOML text.
fn keymap(toml_text: &str) -> Keymap {
    let t: BTreeMap<String, toml::Value> = toml::from_str(toml_text).unwrap();
    Keymap::from_config(&t)
}

fn has_problem(m: &Keymap, needle: &str) -> bool {
    m.problems().iter().any(|p| p.contains(needle))
}

// ----- the table ---------------------------------------------------------------

#[test]
fn the_table_is_in_cmd_order_with_unique_snake_case_ids() {
    let mut ids = HashSet::new();
    for (i, d) in ACTIONS.iter().enumerate() {
        assert_eq!(d.cmd as usize, i, "{} is out of order", d.id);
        assert!(ids.insert(d.id), "duplicate id {}", d.id);
        assert!(
            d.id.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{}",
            d.id
        );
        assert!(!d.label.is_empty() && !d.defaults.is_empty(), "{}", d.id);
        assert_eq!(Cmd::from_id(d.id), Some(d.cmd));
        assert_eq!(d.cmd.def().id, d.id);
    }
    assert_eq!(Cmd::from_id("nope"), None);
    assert_eq!(Cmd::all().count(), ACTIONS.len());
}

#[test]
fn defaults_parse_follow_the_rules_and_never_conflict() {
    let m = Keymap::default();
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    for d in &ACTIONS {
        assert_eq!(
            d.cmd.defaults().len(),
            d.defaults.len(),
            "{}: a default does not parse",
            d.id
        );
        assert_eq!(m.keys(d.cmd), d.cmd.defaults().as_slice(), "{}", d.id);
        assert!(!m.is_custom(d.cmd));
        assert_eq!(m.config_value(d.cmd), None);
        for key in m.keys(d.cmd) {
            assert!(key.supported(), "{}", d.id);
            assert!(
                d.scope != Scope::Everywhere || key.fits_everywhere(),
                "{}",
                d.id
            );
            assert!(d.scope != Scope::Filter || !key.is_printable(), "{}", d.id);
            assert_eq!(m.lookup(d.scope, *key), Some(d.cmd));
            // the canonical spelling is the one in the table
            assert!(
                d.defaults.contains(&key.config_string().as_str()),
                "{}: {}",
                d.id,
                key.config_string()
            );
        }
    }
    // the keys of the old hard-coded TUI
    assert_eq!(m.lookup(Scope::List, k("q")), Some(Cmd::Quit));
    assert_eq!(m.lookup(Scope::List, k("?")), Some(Cmd::Keys));
    assert_eq!(m.lookup(Scope::List, k("ctrl+d")), Some(Cmd::HalfPageDown));
    assert_eq!(m.lookup(Scope::List, k("shift+tab")), Some(Cmd::PrevStatus));
    assert_eq!(m.lookup(Scope::List, k("delete")), Some(Cmd::Delete));
    assert_eq!(m.lookup(Scope::Filter, k("tab")), Some(Cmd::FilterDown));
    assert_eq!(m.lookup(Scope::Filter, k("j")), None, "j is typed");
    assert_eq!(m.label(Cmd::Attach).as_deref(), Some("⏎"));
    assert_eq!(m.label(Cmd::NextStatus).as_deref(), Some("⇥"));
    assert!(Cmd::Keys.required() && Cmd::FilterClear.required());
    assert!(!Cmd::Quit.required());
}

// ----- syntax ------------------------------------------------------------------

#[test]
fn parsing_accepts_characters_names_and_modifiers() {
    let plain = |c: char| ev(KeyCode::Char(c), KeyModifiers::NONE);
    assert_eq!(k("j"), plain('j'));
    assert_eq!(k("?"), plain('?'));
    assert_eq!(k("G"), plain('G'));
    assert_eq!(k("shift+g"), plain('G'), "shift folds into letters");
    assert_eq!(k("SHIFT+G"), plain('G'));
    assert_eq!(k("+"), plain('+'));
    assert_eq!(k(" "), plain(' '));
    assert_eq!(k("space"), plain(' '));
    assert_eq!(k("Space"), plain(' '));
    assert_eq!(k("日"), plain('日'));
    for (name, code) in [
        ("enter", KeyCode::Enter),
        ("Return", KeyCode::Enter),
        ("esc", KeyCode::Esc),
        ("ESCAPE", KeyCode::Esc),
        ("tab", KeyCode::Tab),
        ("backspace", KeyCode::Backspace),
        ("delete", KeyCode::Delete),
        ("del", KeyCode::Delete),
        ("insert", KeyCode::Insert),
        ("home", KeyCode::Home),
        ("end", KeyCode::End),
        ("pageup", KeyCode::PageUp),
        ("pgdn", KeyCode::PageDown),
        ("up", KeyCode::Up),
        ("Down", KeyCode::Down),
        ("left", KeyCode::Left),
        ("right", KeyCode::Right),
        ("f1", KeyCode::F(1)),
        ("F12", KeyCode::F(12)),
        ("f24", KeyCode::F(24)),
    ] {
        assert_eq!(k(name), ev(code, KeyModifiers::NONE), "{name}");
    }
    let ctrl = KeyModifiers::CONTROL;
    assert_eq!(k("ctrl+r"), ev(KeyCode::Char('r'), ctrl));
    assert_eq!(k("Ctrl+R"), k("ctrl+r"), "ctrl+letter has no case");
    assert_eq!(k("ctrl+shift+r"), k("ctrl+r"));
    assert_eq!(k("ctrl++"), ev(KeyCode::Char('+'), ctrl));
    assert_eq!(k("alt+x"), ev(KeyCode::Char('x'), KeyModifiers::ALT));
    assert_eq!(k("alt+X"), ev(KeyCode::Char('X'), KeyModifiers::ALT));
    assert_eq!(k("shift+tab"), ev(KeyCode::BackTab, KeyModifiers::NONE));
    assert_eq!(k("shift+up"), ev(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(
        k("alt+ctrl+f5"),
        ev(KeyCode::F(5), ctrl | KeyModifiers::ALT)
    );
    for (bad, why) in [
        ("", "empty"),
        ("ctrl+", "nothing after"),
        ("shift+1", "shift+"),
        ("shift+space", "shift+"),
        ("foo", "unknown key name"),
        ("ctrl+foo", "unknown key name"),
        ("f0", "unknown key name"),
        ("f25", "unknown key name"),
        ("++", "unknown key name"),
        ("\u{7}", "control character"),
        ("super+x", "unknown key name"),
    ] {
        let e = Key::parse(bad).unwrap_err();
        assert!(e.contains(why), "{bad:?}: {e}");
    }
}

#[test]
fn keys_format_canonically_and_compactly() {
    for (input, canonical, label) in [
        ("j", "j", "j"),
        ("shift+g", "G", "G"),
        ("Enter", "enter", "⏎"),
        ("ESC", "esc", "Esc"),
        ("tab", "tab", "⇥"),
        ("shift+tab", "shift+tab", "⇧⇥"),
        ("ctrl+shift+tab", "ctrl+shift+tab", "^⇧⇥"),
        (" ", "space", "Space"),
        ("pgdn", "pagedown", "PgDn"),
        ("del", "delete", "Del"),
        ("backspace", "backspace", "⌫"),
        ("up", "up", "↑"),
        ("f5", "f5", "F5"),
        ("CTRL+R", "ctrl+r", "^r"),
        ("alt+x", "alt+x", "M-x"),
        ("shift+right", "shift+right", "S-→"),
        ("ctrl++", "ctrl++", "^+"),
    ] {
        let key = k(input);
        assert_eq!(key.config_string(), canonical, "{input}");
        assert_eq!(key.label(), label, "{input}");
    }
}

#[test]
fn terminal_events_compare_equal_to_the_config_keys() {
    let shift = KeyModifiers::SHIFT;
    let ctrl = KeyModifiers::CONTROL;
    // crossterm reports uppercase letters with SHIFT
    assert_eq!(ev(KeyCode::Char('G'), shift), k("G"));
    assert_eq!(ev(KeyCode::Char('g'), shift), k("G"));
    assert_eq!(ev(KeyCode::Char('?'), shift), k("?"));
    assert_eq!(ev(KeyCode::Char('R'), ctrl | shift), k("ctrl+r"));
    assert_eq!(ev(KeyCode::BackTab, shift), k("shift+tab"));
    assert_eq!(ev(KeyCode::Tab, shift), k("shift+tab"));
    // other modifiers never match a binding
    let sup = ev(KeyCode::Char('j'), KeyModifiers::SUPER);
    assert_ne!(sup, k("j"));
    assert!(!sup.supported());
    assert!(!ev(KeyCode::CapsLock, KeyModifiers::NONE).supported());
    assert!(k("ctrl+c").fits_everywhere() && k("alt+x").fits_everywhere());
    assert!(k("f5").fits_everywhere());
    assert!(!k("q").fits_everywhere() && !k("esc").fits_everywhere());
    assert!(k("x").is_printable() && k("shift+g").is_printable());
    assert!(!k("ctrl+x").is_printable() && !k("enter").is_printable());
    // an event round-trips
    assert_eq!(Key::from_event(&k("ctrl+r").event()), k("ctrl+r"));
}

fn arb_key() -> impl Strategy<Value = Key> {
    let code = prop_oneof![
        any::<char>()
            .prop_filter("not a control character", |c| !c.is_control())
            .prop_map(KeyCode::Char),
        (1u8..=24).prop_map(KeyCode::F),
        proptest::sample::select(
            NAMED
                .iter()
                .map(|(_, c)| *c)
                .chain([KeyCode::BackTab])
                .collect::<Vec<_>>()
        ),
    ];
    let mods = (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(c, a, s)| {
        let mut m = KeyModifiers::NONE;
        m.set(KeyModifiers::CONTROL, c);
        m.set(KeyModifiers::ALT, a);
        m.set(KeyModifiers::SHIFT, s);
        m
    });
    (code, mods).prop_map(|(c, m)| Key::from_event(&KeyEvent::new(c, m)))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// Every bindable key formats to a string that parses back to it, and
    /// has a printable label.
    #[test]
    fn format_then_parse_round_trips(key in arb_key()) {
        prop_assert!(key.supported());
        let s = key.config_string();
        prop_assert_eq!(Key::parse(&s), Ok(key), "{}", s);
        let label = key.label();
        prop_assert!(!label.is_empty() && !label.contains(char::is_control));
    }

    /// Whatever parses has one canonical spelling, which parses to the
    /// same key; parsing never panics.
    #[test]
    fn parse_is_canonical(s in "\\PC{0,12}|(ctrl\\+|alt\\+|shift\\+|CTRL\\+){0,3}([a-zA-Z0-9?/+ ]|enter|tab|f[0-9]{1,2}|pgup|space)") {
        if let Ok(key) = Key::parse(&s) {
            prop_assert!(key.supported());
            let canonical = key.config_string();
            prop_assert_eq!(Key::parse(&canonical), Ok(key));
            prop_assert_eq!(Key::parse(&canonical).map(Key::config_string), Ok(canonical));
        }
    }
}

// ----- the keymap ----------------------------------------------------------------

#[test]
fn keys_override_defaults_and_empty_unbinds() {
    let m = keymap(
        r#"
restart = "ctrl+r"
down = ["j", "ctrl+j"]
ack = ""
up = []
"#,
    );
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    assert_eq!(m.keys(Cmd::Restart), [k("ctrl+r")]);
    assert_eq!(m.keys(Cmd::Down), [k("j"), k("ctrl+j")]);
    assert!(m.keys(Cmd::Ack).is_empty() && m.label(Cmd::Ack).is_none());
    assert!(m.keys(Cmd::Up).is_empty());
    // the old key is free, the new one works; the rest keep their defaults
    assert_eq!(m.lookup(Scope::List, k("r")), None);
    assert_eq!(m.lookup(Scope::List, k("ctrl+r")), Some(Cmd::Restart));
    assert_eq!(m.lookup(Scope::List, k("down")), None);
    assert_eq!(m.keys(Cmd::Stop), [k("x")]);
    assert!(m.is_custom(Cmd::Restart) && m.is_custom(Cmd::Ack) && !m.is_custom(Cmd::Stop));
    assert_eq!(m.config_value(Cmd::Ack), Some(vec![]));
    assert_eq!(
        m.config_value(Cmd::Restart),
        Some(vec!["ctrl+r".to_string()])
    );
    // duplicates collapse
    let m = keymap(r#"stop = ["x", "X", "x"]"#);
    assert_eq!(m.keys(Cmd::Stop), [k("x"), k("X")]);
}

#[test]
fn unknown_actions_and_bad_keys_are_reported_and_keep_the_default() {
    let m = keymap(
        r#"
qiut = "q"
frobnicate = "z"
restart = "ctrl+"
stop = ["x", "bogus", 5]
start = 5
new = "ctrl+c"
"#,
    );
    let p = m.problems();
    assert!(
        has_problem(&m, "'qiut' is not an action (did you mean 'quit'?)"),
        "{p:?}"
    );
    assert!(has_problem(&m, "'frobnicate' is not an action"), "{p:?}");
    assert!(
        !has_problem(&m, "frobnicate' is not an action (did"),
        "{p:?}"
    );
    assert!(
        has_problem(
            &m,
            "restart: 'ctrl+' is not a key: nothing after the modifier"
        ),
        "{p:?}"
    );
    assert!(
        has_problem(&m, "restart: no usable key, keeping the default 'r'"),
        "{p:?}"
    );
    assert_eq!(m.keys(Cmd::Restart), [k("r")]);
    // the usable keys of an entry are used
    assert!(has_problem(&m, "stop: 'bogus' is not a key"), "{p:?}");
    assert!(has_problem(&m, "stop: '5' is not a key"), "{p:?}");
    assert_eq!(m.keys(Cmd::Stop), [k("x")]);
    // a wrong type is a problem, not a config error
    assert!(
        has_problem(&m, "start: '5' is not a key: expected a key"),
        "{p:?}"
    );
    assert_eq!(m.keys(Cmd::Start), [k("s")]);
    // ctrl+c is a key like any other: set for `new`, the quit of every
    // screen (which has it by default) loses it
    assert_eq!(m.keys(Cmd::New), [k("ctrl+c")]);
    assert!(m.keys(Cmd::QuitAnywhere).is_empty());
    assert!(
        has_problem(
            &m,
            "'ctrl+c' is bound to both new and quit_anywhere; new keeps it \
             (quit_anywhere has no key left)"
        ),
        "{p:?}"
    );
    // unknown names do not change anything else
    assert_eq!(m.keys(Cmd::Quit), [k("q")]);
}

#[test]
fn printable_keys_cannot_be_bound_while_typing_a_filter() {
    let m = keymap(r#"filter_down = ["j", "ctrl+j"]"#);
    assert!(has_problem(
        &m,
        "filter_down: 'j' would be typed into the filter"
    ));
    assert_eq!(m.keys(Cmd::FilterDown), [k("ctrl+j")]);
    let m = keymap(r#"filter_keep = "x""#);
    assert_eq!(m.keys(Cmd::FilterKeep), [k("enter")], "keeps the default");
    // the same key in two scopes is fine
    let m = keymap(
        r#"
filter_down = "ctrl+j"
down = "ctrl+j"
"#,
    );
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    assert_eq!(m.lookup(Scope::List, k("ctrl+j")), Some(Cmd::Down));
    assert_eq!(m.lookup(Scope::Filter, k("ctrl+j")), Some(Cmd::FilterDown));
}

#[test]
fn conflicts_are_resolved_deterministically_and_reported() {
    // [keys] beats a default: stop loses x
    let m = keymap(r#"restart = "x""#);
    assert_eq!(m.keys(Cmd::Restart), [k("x")]);
    assert!(m.keys(Cmd::Stop).is_empty());
    assert_eq!(m.lookup(Scope::List, k("x")), Some(Cmd::Restart));
    assert!(
        has_problem(
            &m,
            "'x' is bound to both restart and stop; restart keeps it (stop has no key left)"
        ),
        "{:?}",
        m.problems()
    );
    // a loser keeps its other keys
    let m = keymap(r#"new = "k""#);
    assert_eq!(m.keys(Cmd::Up), [k("up"), k("ctrl+p")]);
    assert!(has_problem(
        &m,
        "'k' is bound to both new and up; new keeps it"
    ));
    assert!(!has_problem(&m, "has no key left"));
    // two [keys] entries: the one listed first in the table wins
    let m = keymap(
        r#"
quit = "s"
stop = "s"
"#,
    );
    assert_eq!(m.lookup(Scope::List, k("s")), Some(Cmd::Stop));
    assert!(has_problem(
        &m,
        "'s' is bound to both stop and quit; stop keeps it"
    ));
    assert!(has_problem(
        &m,
        "'s' is bound to both stop and start; stop keeps it"
    ));
    // the same input gives the same result
    assert_eq!(keymap("quit = \"s\"\nstop = \"s\""), m);
    // the keybinding screen's key always wins
    let m = keymap(r#"quit = "?""#);
    assert_eq!(m.lookup(Scope::List, k("?")), Some(Cmd::Keys));
    assert!(m.keys(Cmd::Quit).is_empty());
    assert!(has_problem(
        &m,
        "'?' is bound to both keys and quit; keys keeps it"
    ));
}

/// The quit of every screen is an action like the others: `ctrl+c` by
/// default, another key, or none; its keys are no other action's.
#[test]
fn the_quit_of_every_screen_can_be_rebound_and_unbound() {
    let m = Keymap::default();
    assert_eq!(m.keys(Cmd::QuitAnywhere), [k("ctrl+c")]);
    assert_eq!(
        m.lookup(Scope::Everywhere, k("ctrl+c")),
        Some(Cmd::QuitAnywhere)
    );
    assert_eq!(m.lookup(Scope::List, k("ctrl+c")), None);
    for scope in Scope::ALL {
        assert_eq!(m.owner(scope, k("ctrl+c")), Some(Cmd::QuitAnywhere));
    }
    // unbound: ctrl+c does nothing, and nothing is wrong
    let m = keymap(r#"quit_anywhere = """#);
    assert!(m.keys(Cmd::QuitAnywhere).is_empty());
    assert_eq!(m.lookup(Scope::Everywhere, k("ctrl+c")), None);
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    // ... and is free for another action
    let m = keymap("quit_anywhere = \"\"\nstop = \"ctrl+c\"");
    assert_eq!(m.lookup(Scope::List, k("ctrl+c")), Some(Cmd::Stop));
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    // rebound: it takes the key from the actions of every other screen
    let m = keymap(r#"quit_anywhere = "ctrl+n""#);
    assert_eq!(m.keys(Cmd::QuitAnywhere), [k("ctrl+n")]);
    assert_eq!(m.lookup(Scope::List, k("ctrl+n")), None);
    assert_eq!(m.lookup(Scope::Filter, k("ctrl+n")), None);
    assert!(has_problem(
        &m,
        "'ctrl+n' is bound to both quit_anywhere and down; quit_anywhere keeps it"
    ));
    assert!(has_problem(
        &m,
        "'ctrl+n' is bound to both quit_anywhere and filter_down; quit_anywhere keeps it"
    ));
    // a key the screens need is refused, and the default stays
    for text in [r#"quit_anywhere = "q""#, r#"quit_anywhere = "esc""#] {
        let m = keymap(text);
        assert_eq!(m.keys(Cmd::QuitAnywhere), [k("ctrl+c")], "{text}");
        assert!(
            has_problem(&m, "is a key the screens and text fields need"),
            "{text}: {:?}",
            m.problems()
        );
    }
    let m = keymap(r#"quit_anywhere = ["alt+q", "f10"]"#);
    assert_eq!(m.keys(Cmd::QuitAnywhere), [k("alt+q"), k("f10")]);
    assert!(m.problems().is_empty(), "{:?}", m.problems());
}

#[test]
fn required_actions_cannot_be_unbound() {
    for text in [r#"keys = """#, "keys = []"] {
        let m = keymap(text);
        assert_eq!(m.keys(Cmd::Keys), [k("?")], "{text}");
        assert!(!m.problems().is_empty(), "{text}");
    }
    assert!(has_problem(
        &keymap(r#"keys = """#),
        "keys cannot be unbound; using '?'"
    ));
    let m = keymap("filter_clear = []");
    assert_eq!(m.keys(Cmd::FilterClear), [k("esc")]);
    // rebinding is fine
    let m = keymap(r#"keys = "f1""#);
    assert!(m.problems().is_empty());
    assert_eq!(m.keys(Cmd::Keys), [k("f1")]);
    assert_eq!(m.lookup(Scope::List, k("?")), None);
}

#[test]
fn set_reset_and_config_value() {
    let mut m = Keymap::default();
    m.set(Cmd::Stop, vec![k("ctrl+s"), k("ctrl+s")]);
    assert_eq!(m.keys(Cmd::Stop), [k("ctrl+s")]);
    assert_eq!(m.config_value(Cmd::Stop), Some(vec!["ctrl+s".to_string()]));
    m.set(Cmd::Stop, vec![]);
    assert!(m.keys(Cmd::Stop).is_empty());
    assert_eq!(m.config_value(Cmd::Stop), Some(vec![]));
    m.reset(Cmd::Stop);
    assert_eq!(m.keys(Cmd::Stop), [k("x")]);
    assert_eq!(m.config_value(Cmd::Stop), None);
    assert_eq!(m, Keymap::default());
    // an edit replaces invalid strings of the file
    let mut m = keymap(r#"stop = "bogus""#);
    assert!(!m.problems().is_empty());
    m.set(Cmd::Stop, vec![k("X")]);
    assert!(m.problems().is_empty(), "{:?}", m.problems());
}

#[test]
fn the_screen_keys_are_fixed_and_parse() {
    for (cmd, names, what) in SCREEN_KEYS {
        assert!(!what.is_empty());
        for n in names {
            assert_eq!(screen_cmd(k(n)), Some(cmd), "{n}");
            // never a plain character: those are bound, not commands
            assert!(!k(n).is_printable(), "{n}");
        }
    }
    assert!(is_capture_cancel(k("esc")) && !is_capture_cancel(k("q")));
    assert!(is_yes(k("enter")) && is_yes(k("y")) && !is_yes(k("n")));
    assert!(is_no(k("esc")) && is_no(k("n")));
    assert_eq!(fixed_label(&ANSWER_YES), "⏎");
    for c in ["x", "r", "R", "a", "j", "k", "g", "G", "q", "?", " "] {
        assert_eq!(screen_cmd(k(c)), None, "{c}");
    }
    assert_eq!(screen_cmd(k("ctrl+r")), Some(ScreenCmd::ResetAll));
    assert_eq!(screen_cmd(k("delete")), Some(ScreenCmd::Reset));
    assert_eq!(screen_cmd(k("tab")), Some(ScreenCmd::Add));
}

// ----- the actions for other machines --------------------------------------------

fn keymap_with(toml_text: &str, machines: bool) -> Keymap {
    let t: BTreeMap<String, toml::Value> = toml::from_str(toml_text).unwrap();
    Keymap::with_machines(&t, machines)
}

#[test]
fn without_machines_their_actions_take_no_default_key_and_nothing_conflicts() {
    // `fork = "p"` was fine before `host_groups` took 'p' by default
    let m = keymap_with("fork = \"p\"\nfork_options = \"C\"", false);
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    assert_eq!(m.keys(Cmd::Fork), [k("p")]);
    assert_eq!(m.keys(Cmd::ForkOptions), [k("C")]);
    assert!(m.keys(Cmd::HostGroups).is_empty());
    assert!(m.keys(Cmd::Connect).is_empty());
    assert_eq!(m.lookup(Scope::List, k("p")), Some(Cmd::Fork));
    // (not "changed from the defaults": `doctor` counts these)
    assert!(!m.is_custom(Cmd::Connect) && !m.is_custom(Cmd::HostGroups));
    let m = keymap_with("", false);
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    assert_eq!(m.lookup(Scope::List, k("C")), None);
    assert!(Cmd::all().all(|c| !m.is_custom(c)));
    // a key set for them stays theirs
    let m = keymap_with("connect = \"ctrl+k\"\nhost_groups = \"P\"", false);
    assert!(m.problems().is_empty(), "{:?}", m.problems());
    assert_eq!(m.keys(Cmd::Connect), [k("ctrl+k")]);
    assert_eq!(m.keys(Cmd::HostGroups), [k("P")]);
    // a reset goes back to no key, as without the entry
    let mut m = m;
    m.reset(Cmd::Connect);
    assert!(m.keys(Cmd::Connect).is_empty());
    assert!(m.problems().is_empty(), "{:?}", m.problems());
}

#[test]
fn with_machines_their_default_keys_conflict_as_before() {
    let m = keymap_with("fork = \"p\"", true);
    assert!(
        has_problem(&m, "'p' is bound to both fork and host_groups"),
        "{:?}",
        m.problems()
    );
    assert_eq!(m.keys(Cmd::Connect), [k("C")]);
    // `from_config` is the keymap with machines
    assert_eq!(keymap("fork = \"p\""), m);
    assert!(keymap_with("", true).problems().is_empty());
}

#[test]
fn an_unusable_key_for_a_machine_action_without_machines_leaves_it_unbound_and_says_why() {
    for id in ["connect", "host_groups"] {
        let cmd = if id == "connect" {
            Cmd::Connect
        } else {
            Cmd::HostGroups
        };
        // no machines: nothing to fall back to, said so
        let m = keymap_with(&format!("{id} = \"ctrl+nope\""), false);
        assert!(m.keys(cmd).is_empty(), "{id}: {:?}", m.keys(cmd));
        assert!(has_problem(&m, &format!("{id}: 'ctrl+nope' is not a key")));
        assert!(
            has_problem(
                &m,
                &format!("{id}: no usable key (and no default key without [hosts])")
            ),
            "{id}: {:?}",
            m.problems()
        );
        assert!(
            !has_problem(&m, "keeping the default"),
            "{id}: {:?}",
            m.problems()
        );
        // with machines: the default is kept, as for every other action
        let m = keymap_with(&format!("{id} = \"ctrl+nope\""), true);
        assert_eq!(m.keys(cmd), cmd.defaults().as_slice(), "{id}");
        assert!(
            has_problem(&m, &format!("{id}: no usable key, keeping the default")),
            "{id}: {:?}",
            m.problems()
        );
        // either way the action is not custom: what it has is its default
        for machines in [false, true] {
            let m = keymap_with(&format!("{id} = \"ctrl+nope\""), machines);
            assert!(!m.is_custom(cmd), "{id} {machines}");
        }
    }
}

/// The keybinding screen lists the actions in table order under their
/// sections: each section is one run of the table, none is empty, and a
/// section holds actions of one scope.
#[test]
fn sections_are_runs_of_the_action_table() {
    let order: Vec<Section> = ACTIONS.iter().map(|d| d.cmd.section()).collect();
    let mut runs = order.clone();
    runs.dedup();
    assert_eq!(runs, Section::ALL);
    for section in Section::ALL {
        let mut scopes: Vec<Scope> = ACTIONS
            .iter()
            .filter(|d| d.cmd.section() == section)
            .map(|d| d.scope)
            .collect();
        scopes.dedup();
        assert_eq!(scopes.len(), 1, "{section:?}");
    }
}
