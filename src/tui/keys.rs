//! Key bindings: the action table, key syntax, and the effective keymap.
//!
//! [`ACTIONS`] is the single source of truth for what a key does in the
//! TUI and for every key a hint shows: each action has an id (its name in
//! `[keys]`), a label, the scope it applies in and its default keys. The
//! reducer looks keys up in the [`Keymap`]; the view asks the keymap which
//! key to print (and prints nothing for an unbound action).
//!
//! Key syntax (`[keys]` and the keybinding screen): a single character
//! (`"j"`, `"?"`, `"G"`), a named key (`"enter"`, `"esc"`, `"tab"`,
//! `"space"`, `"up"`, `"f5"`, ...), optionally with modifiers
//! (`"ctrl+r"`, `"alt+x"`, `"shift+tab"`). See [`Key::parse`].
//!
//! Conflicts (one key for two actions of the same scope, or for an action
//! of every screen and any other) are resolved
//! deterministically: an action that must keep a key ([`Cmd::required`])
//! wins, then an action set in `[keys]` beats one using its defaults, and
//! between equals the action listed first in [`ACTIONS`] wins. The loser
//! only loses that key; every conflict is reported.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Where a binding applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// The main screen (the session list).
    List,
    /// While typing a filter: printable keys are typed into the filter, so
    /// only named keys and keys with ctrl or alt can be bound here.
    Filter,
    /// Every screen, dialog and text field: the key is taken before the
    /// screen sees it, so only keys with ctrl or alt and function keys can
    /// be bound here, and such a key is no other action's.
    Everywhere,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::List, Scope::Filter, Scope::Everywhere];

    /// A key of an action here would also be taken as one of an action
    /// there.
    pub fn overlaps(self, other: Scope) -> bool {
        self == other || self == Scope::Everywhere || other == Scope::Everywhere
    }
}

/// A section of the keybinding screen: the actions of the main screen by
/// what they are about, then the other scopes. Only how the screen is laid
/// out: where a key applies is the action's [`Scope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Navigation,
    Groups,
    Sessions,
    Manage,
    View,
    App,
    Filter,
    Everywhere,
}

impl Section {
    pub const ALL: [Section; 8] = [
        Section::Navigation,
        Section::Groups,
        Section::Sessions,
        Section::Manage,
        Section::View,
        Section::App,
        Section::Filter,
        Section::Everywhere,
    ];

    /// The heading on the keybinding screen.
    pub fn title(self) -> &'static str {
        match self {
            Section::Navigation => "NAVIGATION",
            Section::Groups => "GROUPS",
            Section::Sessions => "SESSIONS",
            Section::Manage => "MANAGE",
            Section::View => "FILTER AND VIEW",
            Section::App => "APP",
            Section::Filter => "WHILE TYPING A FILTER",
            Section::Everywhere => "EVERY SCREEN",
        }
    }
}

/// A TUI action a key can be bound to. The discriminant indexes
/// [`ACTIONS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cmd {
    Down,
    Up,
    Top,
    Bottom,
    PageDown,
    PageUp,
    HalfPageDown,
    HalfPageUp,
    Collapse,
    Expand,
    ToggleGroup,
    Attach,
    New,
    NewChild,
    Fork,
    ForkOptions,
    Start,
    Stop,
    Restart,
    Delete,
    Rename,
    Move,
    CopyName,
    Ack,
    NextWaiting,
    Recover,
    ToggleArchived,
    Filter,
    NextStatus,
    PrevStatus,
    ClearFilters,
    Keys,
    Notify,
    Connect,
    HostGroups,
    Quit,
    FilterDown,
    FilterUp,
    FilterKeep,
    FilterClear,
    QuitAnywhere,
}

/// One row of the action table.
#[derive(Debug)]
pub struct ActionDef {
    pub cmd: Cmd,
    /// The name in `[keys]`.
    pub id: &'static str,
    /// What the action does (the keybinding screen).
    pub label: &'static str,
    pub scope: Scope,
    /// Default keys, in the `[keys]` syntax; the first one is the key hints
    /// show.
    pub defaults: &'static [&'static str],
}

const fn def(
    cmd: Cmd,
    id: &'static str,
    label: &'static str,
    scope: Scope,
    defaults: &'static [&'static str],
) -> ActionDef {
    ActionDef {
        cmd,
        id,
        label,
        scope,
        defaults,
    }
}

/// Every action, in [`Cmd`] order (the order of the keybinding screen and
/// of conflict resolution): the command, its `[keys]` name, its label, its
/// scope and its default keys.
#[rustfmt::skip]
pub static ACTIONS: [ActionDef; 41] = {
    use Scope::{Everywhere, Filter, List};
    [
        def(Cmd::Down,           "down",            "Move down",                   List,   &["j", "down", "ctrl+n"]),
        def(Cmd::Up,             "up",              "Move up",                     List,   &["k", "up", "ctrl+p"]),
        def(Cmd::Top,            "top",             "Go to the top",               List,   &["g", "home"]),
        def(Cmd::Bottom,         "bottom",          "Go to the bottom",            List,   &["G", "end"]),
        def(Cmd::PageDown,       "page_down",       "Page down",                   List,   &["pagedown"]),
        def(Cmd::PageUp,         "page_up",         "Page up",                     List,   &["pageup"]),
        def(Cmd::HalfPageDown,   "half_page_down",  "Half a page down",            List,   &["ctrl+d"]),
        def(Cmd::HalfPageUp,     "half_page_up",    "Half a page up",              List,   &["ctrl+u"]),
        def(Cmd::Collapse,       "collapse",        "Collapse group",              List,   &["h", "left"]),
        def(Cmd::Expand,         "expand",          "Expand group",                List,   &["l", "right"]),
        def(Cmd::ToggleGroup,    "toggle_group",    "Toggle group",                List,   &["space"]),
        def(Cmd::Attach,         "attach",          "Attach (fold a group)",       List,   &["enter"]),
        def(Cmd::New,            "new",             "New session",                 List,   &["n"]),
        def(Cmd::NewChild,       "new_child",       "New child session",           List,   &["c"]),
        def(Cmd::Fork,           "fork",            "Fork session",                List,   &["f"]),
        def(Cmd::ForkOptions,    "fork_options",    "Fork with options",           List,   &["F"]),
        def(Cmd::Start,          "start",           "Start",                       List,   &["s"]),
        def(Cmd::Stop,           "stop",            "Stop",                        List,   &["x"]),
        def(Cmd::Restart,        "restart",         "Restart",                     List,   &["r"]),
        def(Cmd::Delete,         "delete",          "Delete session or group",     List,   &["d", "delete"]),
        def(Cmd::Rename,         "rename",          "Rename session or group",     List,   &["R"]),
        def(Cmd::Move,           "move",            "Move to a group",             List,   &["m"]),
        def(Cmd::CopyName,       "copy_name",       "Copy session name",           List,   &["y"]),
        def(Cmd::Ack,            "ack",             "Acknowledge a finished turn", List,   &["a"]),
        def(Cmd::NextWaiting,    "next_waiting",    "Next waiting session",        List,   &["w"]),
        def(Cmd::Recover,        "recover",         "Recover sessions",            List,   &["v"]),
        def(Cmd::ToggleArchived, "toggle_archived", "Show / hide archived",        List,   &["A"]),
        def(Cmd::Filter,         "filter",          "Filter",                      List,   &["/"]),
        def(Cmd::NextStatus,     "next_status",     "Next status filter",          List,   &["tab"]),
        def(Cmd::PrevStatus,     "prev_status",     "Previous status filter",      List,   &["shift+tab"]),
        def(Cmd::ClearFilters,   "clear_filters",   "Clear filters",               List,   &["esc"]),
        def(Cmd::Keys,           "keys",            "Key bindings (this screen)",  List,   &["?"]),
        def(Cmd::Notify,         "notify",          "Notifications and sounds",    List,   &["N"]),
        def(Cmd::Connect,        "connect",         "Connect / disconnect machine", List,  &["C"]),
        def(Cmd::HostGroups,     "host_groups",     "Groups shown of a machine",   List,   &["p"]),
        def(Cmd::Quit,           "quit",            "Quit",                        List,   &["q"]),
        def(Cmd::FilterDown,     "filter_down",     "Move down",                   Filter, &["down", "tab", "ctrl+n"]),
        def(Cmd::FilterUp,       "filter_up",       "Move up",                     Filter, &["up", "shift+tab", "ctrl+p"]),
        def(Cmd::FilterKeep,     "filter_keep",     "Keep the filter",             Filter, &["enter"]),
        def(Cmd::FilterClear,    "filter_clear",    "Clear the filter",            Filter, &["esc"]),
        def(Cmd::QuitAnywhere,   "quit_anywhere",   "Quit from any screen",        Everywhere, &["ctrl+c"]),
    ]
};

impl Cmd {
    pub fn def(self) -> &'static ActionDef {
        &ACTIONS[self as usize]
    }

    pub fn id(self) -> &'static str {
        self.def().id
    }

    pub fn label(self) -> &'static str {
        self.def().label
    }

    pub fn scope(self) -> Scope {
        self.def().scope
    }

    /// The section of the keybinding screen the action is listed in. The
    /// sections follow the order of [`ACTIONS`], so each is one run of it.
    pub fn section(self) -> Section {
        match self.scope() {
            Scope::Filter => Section::Filter,
            Scope::Everywhere => Section::Everywhere,
            Scope::List if self < Cmd::Collapse => Section::Navigation,
            Scope::List if self < Cmd::Attach => Section::Groups,
            Scope::List if self < Cmd::Delete => Section::Sessions,
            Scope::List if self < Cmd::ToggleArchived => Section::Manage,
            Scope::List if self < Cmd::Keys => Section::View,
            Scope::List => Section::App,
        }
    }

    /// Actions that can never be unbound: the one that opens the keybinding
    /// screen (so it can always be reached to fix the keys) and the one that
    /// leaves the filter input (so typing a filter can always be left).
    pub fn required(self) -> bool {
        matches!(self, Cmd::Keys | Cmd::FilterClear)
    }

    pub fn from_id(id: &str) -> Option<Cmd> {
        ACTIONS.iter().find(|d| d.id == id).map(|d| d.cmd)
    }

    pub fn all() -> impl Iterator<Item = Cmd> {
        ACTIONS.iter().map(|d| d.cmd)
    }

    /// The default keys (the table's strings, parsed).
    pub fn defaults(self) -> Vec<Key> {
        self.def()
            .defaults
            .iter()
            .filter_map(|s| Key::parse(s).ok())
            .collect()
    }
}

// ----- keys ------------------------------------------------------------------

/// A key with its modifiers, normalised so that what a terminal sends and
/// what the config says compare equal: shift is folded into characters
/// (`G`, not `shift+g`), ctrl with a letter is case-insensitive (terminals
/// cannot tell `ctrl+r` from `ctrl+shift+r`), shift+tab is `BackTab`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    code: KeyCode,
    mods: KeyModifiers,
}

/// Modifiers a binding can use.
const MODS: KeyModifiers = KeyModifiers::CONTROL
    .union(KeyModifiers::ALT)
    .union(KeyModifiers::SHIFT);

/// Named keys: config name (canonical first), code.
const NAMED: [(&str, KeyCode); 20] = [
    ("enter", KeyCode::Enter),
    ("return", KeyCode::Enter),
    ("esc", KeyCode::Esc),
    ("escape", KeyCode::Esc),
    ("tab", KeyCode::Tab),
    ("backspace", KeyCode::Backspace),
    ("delete", KeyCode::Delete),
    ("del", KeyCode::Delete),
    ("insert", KeyCode::Insert),
    ("ins", KeyCode::Insert),
    ("home", KeyCode::Home),
    ("end", KeyCode::End),
    ("pageup", KeyCode::PageUp),
    ("pgup", KeyCode::PageUp),
    ("pagedown", KeyCode::PageDown),
    ("pgdn", KeyCode::PageDown),
    ("up", KeyCode::Up),
    ("down", KeyCode::Down),
    ("left", KeyCode::Left),
    ("right", KeyCode::Right),
];

const NAMES_HELP: &str = "a single character, or enter, esc, tab, backspace, delete, insert, \
                          home, end, pageup, pagedown, up, down, left, right, space, f1-f24; \
                          with ctrl+, alt+ or shift+ in front";

impl Key {
    fn normalized(code: KeyCode, mut mods: KeyModifiers) -> Key {
        let code = match code {
            KeyCode::Char(c) => {
                let shift = mods.contains(KeyModifiers::SHIFT);
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::Char(if mods.contains(KeyModifiers::CONTROL) {
                    c.to_ascii_lowercase()
                } else if shift {
                    c.to_ascii_uppercase()
                } else {
                    c
                })
            }
            KeyCode::BackTab => {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            }
            KeyCode::Tab if mods.contains(KeyModifiers::SHIFT) => {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            }
            other => other,
        };
        Key { code, mods }
    }

    /// The key of a terminal event.
    pub fn from_event(e: &KeyEvent) -> Key {
        Key::normalized(e.code, e.modifiers)
    }

    /// A key event for this key (tests, key simulation).
    pub fn event(self) -> KeyEvent {
        KeyEvent::new(self.code, self.mods)
    }

    pub fn code(self) -> KeyCode {
        self.code
    }

    pub fn mods(self) -> KeyModifiers {
        self.mods
    }

    /// Parse the `[keys]` syntax: modifiers (`ctrl+`, `alt+`, `shift+`, any
    /// case, any order) then a single character (case-sensitive) or a key
    /// name (any case). `shift+` only combines with letters (`shift+g` is
    /// `G`) and named keys (`shift+tab`).
    pub fn parse(s: &str) -> Result<Key, String> {
        const PREFIXES: [(&str, KeyModifiers); 3] = [
            ("ctrl+", KeyModifiers::CONTROL),
            ("alt+", KeyModifiers::ALT),
            ("shift+", KeyModifiers::SHIFT),
        ];
        let mut rest = s;
        let mut mods = KeyModifiers::NONE;
        while let Some((p, m)) = PREFIXES.into_iter().find(|(p, _)| {
            rest.get(..p.len())
                .is_some_and(|h| h.eq_ignore_ascii_case(p))
        }) {
            mods |= m;
            rest = &rest[p.len()..];
        }
        let mut chars = rest.chars();
        let code = match (chars.next(), chars.next()) {
            (None, _) if mods.is_empty() => return Err("empty key".into()),
            (None, _) => return Err("nothing after the modifier".into()),
            (Some(c), None) => {
                if c.is_control() {
                    return Err("a control character is not a key".into());
                }
                KeyCode::Char(c)
            }
            _ => named(rest).ok_or_else(|| format!("unknown key name (use {NAMES_HELP})"))?,
        };
        if let KeyCode::Char(c) = code {
            if mods.contains(KeyModifiers::SHIFT) && !c.is_ascii_alphabetic() {
                return Err(format!(
                    "shift+ only combines with letters and named keys; write the shifted \
                     character itself instead of shift+{}",
                    if c == ' ' {
                        "space".to_string()
                    } else {
                        c.to_string()
                    }
                ));
            }
        }
        Ok(Key::normalized(code, mods))
    }

    /// The canonical `[keys]` spelling (what the keybinding screen saves).
    pub fn config_string(self) -> String {
        let mut s = String::new();
        if self.mods.contains(KeyModifiers::CONTROL) {
            s.push_str("ctrl+");
        }
        if self.mods.contains(KeyModifiers::ALT) {
            s.push_str("alt+");
        }
        if self.mods.contains(KeyModifiers::SHIFT) {
            s.push_str("shift+");
        }
        match self.code {
            KeyCode::BackTab => s.push_str("shift+tab"),
            KeyCode::Char(' ') => s.push_str("space"),
            KeyCode::Char(c) => s.push(c),
            KeyCode::F(n) => s.push_str(&format!("f{n}")),
            code => s.push_str(
                NAMED
                    .iter()
                    .find(|(_, c)| *c == code)
                    .map_or("?", |(n, _)| n),
            ),
        }
        s
    }

    /// How hints show the key: compact (`⏎`, `^r`, `PgDn`, `M-x`).
    pub fn label(self) -> String {
        let base = match self.code {
            KeyCode::Enter => "⏎".to_string(),
            KeyCode::Esc => "Esc".into(),
            KeyCode::Tab => "⇥".into(),
            KeyCode::BackTab => "⇧⇥".into(),
            KeyCode::Backspace => "⌫".into(),
            KeyCode::Delete => "Del".into(),
            KeyCode::Insert => "Ins".into(),
            KeyCode::Home => "Home".into(),
            KeyCode::End => "End".into(),
            KeyCode::PageUp => "PgUp".into(),
            KeyCode::PageDown => "PgDn".into(),
            KeyCode::Up => "↑".into(),
            KeyCode::Down => "↓".into(),
            KeyCode::Left => "←".into(),
            KeyCode::Right => "→".into(),
            KeyCode::F(n) => format!("F{n}"),
            KeyCode::Char(' ') => "Space".into(),
            KeyCode::Char(c) => c.to_string(),
            _ => "?".into(),
        };
        let mut s = String::new();
        if self.mods.contains(KeyModifiers::CONTROL) {
            s.push('^');
        }
        if self.mods.contains(KeyModifiers::ALT) {
            s.push_str("M-");
        }
        if self.mods.contains(KeyModifiers::SHIFT) {
            s.push_str("S-");
        }
        s.push_str(&base);
        s
    }

    /// Whether this key can be bound at all (a key `parse` can produce).
    pub fn supported(self) -> bool {
        let code_ok = match self.code {
            KeyCode::Char(c) => !c.is_control(),
            KeyCode::F(n) => (1..=24).contains(&n),
            KeyCode::BackTab => true,
            code => NAMED.iter().any(|(_, c)| *c == code),
        };
        code_ok && MODS.contains(self.mods)
    }

    /// A key a text field takes as text (a character without ctrl/alt).
    pub fn is_printable(self) -> bool {
        matches!(self.code, KeyCode::Char(_))
            && !self
                .mods
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    }

    /// A key an action of [`Scope::Everywhere`] can have: one with ctrl or
    /// alt, or a function key (no text field and no question takes those
    /// as an answer).
    pub fn fits_everywhere(self) -> bool {
        matches!(self.code, KeyCode::F(_))
            || self
                .mods
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    }
}

fn named(name: &str) -> Option<KeyCode> {
    let lower = name.to_ascii_lowercase();
    if lower == "space" {
        return Some(KeyCode::Char(' '));
    }
    if let Some(n) = lower.strip_prefix('f') {
        if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
            return n
                .parse()
                .ok()
                .filter(|n| (1..=24).contains(n))
                .map(KeyCode::F);
        }
    }
    NAMED.iter().find(|(n, _)| *n == lower).map(|(_, c)| *c)
}

// ----- the keymap ----------------------------------------------------------------

/// What `[keys]` says about one action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Setting {
    /// The keys it names that parse (in order, without duplicates). Empty
    /// with nothing invalid: the action is unbound.
    keys: Vec<Key>,
    /// What does not parse: the text and why.
    invalid: Vec<(String, String)>,
}

/// The effective bindings: defaults, `[keys]` and edits from the keybinding
/// screen, with conflicts resolved. Cheap to query on every frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    /// Per action ([`Cmd`] index): its `[keys]` entry, if it has one.
    settings: Vec<Option<Setting>>,
    /// Names in `[keys]` that are not actions.
    unknown: Vec<String>,
    /// Per action: the keys it ends up with.
    bound: Vec<Vec<Key>>,
    problems: Vec<String>,
    /// Other machines are configured (`[hosts]`): only then do their
    /// actions ([`Cmd::Connect`], [`Cmd::HostGroups`]) take default keys.
    machines: bool,
}

impl Default for Keymap {
    fn default() -> Keymap {
        Keymap::from_config(&BTreeMap::new())
    }
}

/// Text of a config value for messages.
fn value_text(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The closest action id to a misspelt one, if one is close.
fn suggest(name: &str) -> Option<&'static str> {
    fn distance(a: &str, b: &str) -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut cur = vec![i + 1];
            for (j, cb) in b.iter().enumerate() {
                let sub = prev[j] + usize::from(ca != *cb);
                cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
            }
            prev = cur;
        }
        prev[b.len()]
    }
    let lower = name.to_lowercase().replace('-', "_");
    // One edit for short names, two for longer ones ("x" is not "up",
    // "qiut" is "quit").
    let max = if lower.chars().count() <= 3 { 1 } else { 2 };
    ACTIONS
        .iter()
        .map(|d| (distance(&lower, d.id), d.id))
        .filter(|(d, _)| *d <= max)
        .min_by_key(|(d, _)| *d)
        .map(|(_, id)| id)
}

/// A list of keys for messages: `'j', 'down'`.
fn quoted(keys: &[Key]) -> String {
    keys.iter()
        .map(|k| format!("'{}'", k.config_string()))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Keymap {
    /// The keymap for a `[keys]` table with other machines configured
    /// ([`Keymap::with_machines`]). Never fails: what cannot be used is
    /// reported by [`Keymap::problems`] and left at its default.
    pub fn from_config(keys: &BTreeMap<String, toml::Value>) -> Keymap {
        Keymap::with_machines(keys, true)
    }

    /// The keymap for a `[keys]` table; `machines`: other machines are
    /// configured. Without them their actions take no default key (a key
    /// set for them in `[keys]` stays theirs), so their defaults conflict
    /// with nothing a user without `[hosts]` bound.
    pub fn with_machines(keys: &BTreeMap<String, toml::Value>, machines: bool) -> Keymap {
        let mut settings: Vec<Option<Setting>> = vec![None; ACTIONS.len()];
        let mut unknown = Vec::new();
        for (name, value) in keys {
            let Some(cmd) = Cmd::from_id(name) else {
                unknown.push(match suggest(name) {
                    Some(s) => format!("'{name}' is not an action (did you mean '{s}'?)"),
                    None => format!("'{name}' is not an action"),
                });
                continue;
            };
            let mut s = Setting::default();
            fn add(text: &str, s: &mut Setting) {
                if text.is_empty() {
                    return;
                }
                match Key::parse(text) {
                    Ok(k) if !s.keys.contains(&k) => s.keys.push(k),
                    Ok(_) => {}
                    Err(e) => s.invalid.push((text.to_string(), e)),
                }
            }
            match value {
                toml::Value::String(text) => add(text, &mut s),
                toml::Value::Array(items) => {
                    for item in items {
                        match item.as_str() {
                            Some(text) => add(text, &mut s),
                            None => s.invalid.push((
                                value_text(item),
                                "expected a string like \"x\" or \"ctrl+r\"".into(),
                            )),
                        }
                    }
                }
                other => s.invalid.push((
                    value_text(other),
                    "expected a key (\"x\") or a list of keys ([\"x\", \"ctrl+r\"])".into(),
                )),
            }
            settings[cmd as usize] = Some(s);
        }
        let mut k = Keymap {
            settings,
            unknown,
            bound: vec![Vec::new(); ACTIONS.len()],
            problems: Vec::new(),
            machines,
        };
        k.resolve();
        k
    }

    /// The default keys of `cmd` here: none for the actions for other
    /// machines while there are none.
    pub fn default_keys(&self, cmd: Cmd) -> Vec<Key> {
        if !self.machines && matches!(cmd, Cmd::Connect | Cmd::HostGroups) {
            return Vec::new();
        }
        cmd.defaults()
    }

    /// Recompute the effective bindings and the problems.
    fn resolve(&mut self) {
        let mut problems = self.unknown.clone();
        // Candidate keys and priority (0 required, 1 set in [keys], 2 default).
        let mut cands: Vec<(Vec<Key>, u8)> = Vec::with_capacity(ACTIONS.len());
        for d in &ACTIONS {
            let cmd = d.cmd;
            let id = d.id;
            // (the defaults follow every rule; only [keys] can break them)
            let (mut keys, mut prio) = match &self.settings[cmd as usize] {
                None => (self.default_keys(cmd), 2),
                Some(s) => {
                    for (text, why) in &s.invalid {
                        problems.push(format!("{id}: '{text}' is not a key: {why}"));
                    }
                    let mut usable = s.keys.clone();
                    usable.retain(|k| {
                        if d.scope == Scope::Everywhere && !k.fits_everywhere() {
                            problems.push(format!(
                                "{id}: '{}' is a key the screens and text fields need (use \
                                 one with ctrl+ or alt+, or a function key)",
                                k.config_string()
                            ));
                            false
                        } else if d.scope == Scope::Filter && k.is_printable() {
                            problems.push(format!(
                                "{id}: '{}' would be typed into the filter (use a named key \
                                 or one with ctrl+ or alt+)",
                                k.config_string()
                            ));
                            false
                        } else {
                            true
                        }
                    });
                    // Only an empty entry unbinds: one whose keys are all
                    // unusable keeps the default (a typo never hides an
                    // action).
                    if usable.is_empty() && (!s.invalid.is_empty() || !s.keys.is_empty()) {
                        let def = self.default_keys(cmd);
                        problems.push(if def.is_empty() {
                            format!("{id}: no usable key (and no default key without [hosts])")
                        } else {
                            format!("{id}: no usable key, keeping the default {}", quoted(&def))
                        });
                        (def, 2)
                    } else {
                        (usable, 1)
                    }
                }
            };
            if cmd.required() {
                if keys.is_empty() {
                    keys = cmd.defaults();
                    problems.push(format!("{id} cannot be unbound; using {}", quoted(&keys)));
                }
                prio = 0;
            }
            cands.push((keys, prio));
        }
        let mut order: Vec<usize> = (0..ACTIONS.len()).collect();
        order.sort_by_key(|&i| cands[i].1);
        let mut bound: Vec<Vec<Key>> = vec![Vec::new(); ACTIONS.len()];
        let mut owners: Vec<(Scope, Key, Cmd)> = Vec::new();
        for i in order {
            let d = &ACTIONS[i];
            let mut lost = Vec::new();
            for k in &cands[i].0 {
                match owners
                    .iter()
                    .find(|(s, o, _)| s.overlaps(d.scope) && o == k)
                {
                    Some(&(_, _, winner)) => lost.push((*k, winner)),
                    None => {
                        owners.push((d.scope, *k, d.cmd));
                        bound[i].push(*k);
                    }
                }
            }
            for (k, winner) in lost {
                let left = if bound[i].is_empty() {
                    format!(" ({} has no key left)", d.id)
                } else {
                    String::new()
                };
                problems.push(format!(
                    "'{}' is bound to both {} and {}; {} keeps it{left}",
                    k.config_string(),
                    winner.id(),
                    d.id,
                    winner.id()
                ));
            }
        }
        self.bound = bound;
        self.problems = problems;
    }

    /// The keys an action ends up with (empty: unbound).
    pub fn keys(&self, cmd: Cmd) -> &[Key] {
        &self.bound[cmd as usize]
    }

    /// The key hints show for an action: its first key (none: unbound, the
    /// hint is left out).
    pub fn label(&self, cmd: Cmd) -> Option<String> {
        self.keys(cmd).first().map(|k| k.label())
    }

    /// The action a key triggers in `scope`.
    pub fn lookup(&self, scope: Scope, key: Key) -> Option<Cmd> {
        ACTIONS
            .iter()
            .find(|d| d.scope == scope && self.bound[d.cmd as usize].contains(&key))
            .map(|d| d.cmd)
    }

    /// The action that has `key` where an action of `scope` would take it
    /// (in `scope`, or everywhere; for [`Scope::Everywhere`]: anywhere).
    pub fn owner(&self, scope: Scope, key: Key) -> Option<Cmd> {
        ACTIONS
            .iter()
            .find(|d| d.scope.overlaps(scope) && self.bound[d.cmd as usize].contains(&key))
            .map(|d| d.cmd)
    }

    /// What the config (and the keybinding screen) got wrong, for the TUI
    /// notice, the keybinding screen and `doctor`.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// The action's keys differ from its defaults.
    pub fn is_custom(&self, cmd: Cmd) -> bool {
        self.keys(cmd) != self.default_keys(cmd).as_slice()
    }

    /// Bind exactly these keys (empty: unbind), as `[keys]` would.
    pub fn set(&mut self, cmd: Cmd, keys: Vec<Key>) {
        let mut unique: Vec<Key> = Vec::with_capacity(keys.len());
        for k in keys {
            if !unique.contains(&k) {
                unique.push(k);
            }
        }
        self.settings[cmd as usize] = Some(Setting {
            keys: unique,
            invalid: Vec::new(),
        });
        self.resolve();
    }

    /// Back to the default keys (no `[keys]` entry).
    pub fn reset(&mut self, cmd: Cmd) {
        self.settings[cmd as usize] = None;
        self.resolve();
    }

    /// What the action's `[keys]` entry says: `None` when it has none (the
    /// default applies), else the keys in the canonical syntax (empty:
    /// unbound). Invalid strings are not repeated (only used after an edit,
    /// which replaces them).
    pub fn config_value(&self, cmd: Cmd) -> Option<Vec<String>> {
        self.settings[cmd as usize]
            .as_ref()
            .map(|s| s.keys.iter().map(|k| k.config_string()).collect())
    }
}

// ----- the keybinding screen's own keys --------------------------------------------

/// What a key does on the keybinding screen. These keys are fixed (not in
/// `[keys]`), so the screen can always be used and left, and none of them
/// is a plain character: a character (or any other key that is not one of
/// these) pressed on the screen is bound to the selected action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenCmd {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
    /// Capture a key that replaces the action's keys.
    Set,
    /// Capture a key added to the action's keys.
    Add,
    Unbind,
    /// Back to the action's default keys.
    Reset,
    ResetAll,
    Close,
}

/// The keybinding screen's keys, with the words its hint line shows.
pub const SCREEN_KEYS: [(ScreenCmd, &[&str], &str); 12] = [
    (ScreenCmd::Up, &["up", "ctrl+p"], "up"),
    (ScreenCmd::Down, &["down", "ctrl+n"], "down"),
    (ScreenCmd::PageUp, &["pageup"], "page up"),
    (ScreenCmd::PageDown, &["pagedown"], "page down"),
    (ScreenCmd::Top, &["home"], "top"),
    (ScreenCmd::Bottom, &["end"], "bottom"),
    (ScreenCmd::Set, &["enter"], "set"),
    (ScreenCmd::Add, &["tab"], "add"),
    (ScreenCmd::Unbind, &["backspace"], "unbind"),
    (ScreenCmd::Reset, &["delete"], "reset"),
    (ScreenCmd::ResetAll, &["ctrl+r"], "reset all"),
    (ScreenCmd::Close, &["esc"], "close"),
];

/// Cancels a key capture (so Esc itself can only be bound in the file).
pub const CAPTURE_CANCEL: &str = "esc";
/// Answers in the keybinding screen's questions (take a key, reset all).
pub const ANSWER_YES: [&str; 2] = ["enter", "y"];
pub const ANSWER_NO: [&str; 2] = ["esc", "n"];

/// Whether `key` is one of the keys `names` (in the `[keys]` syntax).
pub fn matches_any(key: Key, names: &[&str]) -> bool {
    names.iter().any(|n| Key::parse(n).is_ok_and(|k| k == key))
}

/// The keybinding screen's action for a key.
pub fn screen_cmd(key: Key) -> Option<ScreenCmd> {
    SCREEN_KEYS
        .iter()
        .find(|(_, names, _)| matches_any(key, names))
        .map(|(c, _, _)| *c)
}

pub fn is_capture_cancel(key: Key) -> bool {
    matches_any(key, &[CAPTURE_CANCEL])
}

pub fn is_yes(key: Key) -> bool {
    matches_any(key, &ANSWER_YES)
}

pub fn is_no(key: Key) -> bool {
    matches_any(key, &ANSWER_NO)
}

/// The label of the first key of a fixed key list (`["enter", "y"]` → `⏎`).
pub fn fixed_label(names: &[&str]) -> String {
    names
        .first()
        .and_then(|n| Key::parse(n).ok())
        .map_or_else(String::new, |k| k.label())
}

#[cfg(test)]
mod tests;
