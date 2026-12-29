//! Agent detection (M3, docs/07). Two questions, two very different answers.
//!
//! **Which agent is this?** The pane's running processes (docs/07 §2.1), passed
//! in as `running`. An agent is a program, so this is ground truth; a pane that
//! merely *prints* "claude" is a shell. Where processes can't be seen (Windows,
//! a remote pane) it falls back to text, ranked by how deliberate that text is —
//! spawn command, then OSC title, then output — with names that double as
//! ordinary words (`amp`, `cursor`, `droid`, `grok`, `pi`) believed only from
//! the first two. Identity is configurable: see `[identity]` in the manifests.
//!
//! **What state is it in?** Inferred from what's on screen via a small
//! **manifest** engine: a set of rules, each tied to a screen region (the OSC
//! title or the recent bottom text), a priority, and one or more conditions
//! (substrings / a spinner glyph). The highest-priority matching rule wins. Built-in rules cover the
//! markers common to modern agent CLIs plus a few per-agent quirks; **users can
//! add or override rules** by dropping `*.toml` files in `~/.luvus/manifests/`
//! (loaded at startup, merged by priority) so detection can be fixed or extended
//! for any agent without recompiling.
//!
//! A recognised agent is *working* only when a rule proves it (a spinner, an
//! interrupt hint) — raw output never counts, so a launching CLI's welcome
//! screen or a scrolling log can't fake the state. Plain shells (no markers to
//! match) fall back to output activity, gated by whether the user typed
//! recently, so keystroke echo at a prompt is never misread as work. luvus's
//! status debounce (docs/07, `QUIET_DWELL`) supplies stability: a momentary
//! non-match can't flip a working agent to idle.

use std::path::Path;

use serde::Deserialize;

use crate::terminal::vt::VtEngine;
use crate::ui::theme::State;

/// The runtime identity form is owned so `~/.luvus/manifests/*.toml` can refine
/// a built-in agent or teach Luvus one it has never heard of.
#[derive(Clone)]
struct AgentIdent {
    name: String,
    distinct: Vec<String>,
    ambiguous: Vec<String>,
    binary_matcher: Option<fn(&str) -> bool>,
    /// Adapter check for a wrapper that rewrites argv0 or execs a differently
    /// named binary. Returns the identifying token's index in the lowercased
    /// argv. Cleared when a manifest replaces the agent's identity.
    argv_script: Option<crate::agent::types::ArgvScript>,
    interpreter_packages: Vec<String>,
    interpreter_scripts: Vec<String>,
    overlap_priority: u8,
}

impl AgentIdent {
    /// Every identifying string, deliberate placement assumed.
    fn all(&self) -> impl Iterator<Item = &String> {
        self.distinct.iter().chain(self.ambiguous.iter())
    }
}

/// The built-in registry, in runtime form.
fn builtin_agents() -> Vec<AgentIdent> {
    crate::agent::registry::descriptors()
        .iter()
        .map(|agent| AgentIdent {
            name: agent.id.to_string(),
            distinct: agent
                .identity
                .distinct
                .iter()
                .map(|value| value.to_string())
                .collect(),
            ambiguous: agent
                .identity
                .ambiguous
                .iter()
                .map(|value| value.to_string())
                .collect(),
            binary_matcher: agent.identity.binary_matcher,
            argv_script: crate::agent::cursor::argv_script(agent.id)
                .or_else(|| crate::agent::antigravity::argv_script(agent.id)),
            interpreter_packages: agent
                .identity
                .interpreter_packages
                .iter()
                .map(|value| value.to_string())
                .collect(),
            interpreter_scripts: agent
                .identity
                .interpreter_scripts
                .iter()
                .map(|value| value.to_string())
                .collect(),
            overlap_priority: agent.identity.overlap_priority,
        })
        .collect()
}

// ── markers (matched case-insensitively) ─────────────────────────────────────

/// Confirmation / permission prompts that mean the agent is waiting on the user.
const BLOCKED_PROMPTS: &[&str] = &[
    "do you want to proceed",
    "do you want to continue",
    "waiting for approval",
    "waiting for user confirmation",
    "waiting for confirmation",
    "run this command?",
    "allow command?",
    "allow this command",
    "allow editing file",
    "allow creating file",
    "allow execution",
    "apply this change",
    "confirm tool call",
    "invoke tool",
    "write to this file?",
    "proceed (y)",
    "run (once) (y)",
    "skip (esc or n)",
    "esc or n or p",
    "reject & propose changes",
    "press enter to confirm",
    "enter to submit answer",
    "yes, allow",
    "no, cancel",
    "allow all for this session",
    "allow all for every session",
    "deny with feedback",
    "keep (n)",
    "(y) (enter)",
    "yes (y)",
    "(y/n)",
    "[y/n]",
    "yes/no",
    "❯ 1.",
    "1. yes",
    "press enter to continue",
];

/// OSC-title strings that flag a confirmation (e.g. codex, amp).
const BLOCKED_TITLES: &[&str] = &["action required", "confirmation needed"];

/// Interrupt hints an agent shows only while generating.
const WORKING_HINTS: &[&str] = &[
    "esc to interrupt",
    "esc to cancel",
    "esc to stop",
    "esc interrupt",
    "esc again to cancel",
    "ctrl+c to stop",
    "ctrl+c to interrupt",
    "ctrl-c to interrupt",
    "interrupt to stop",
];

// ── engine ───────────────────────────────────────────────────────────────────

/// The part of the screen a rule looks at.
#[derive(Clone, Copy, PartialEq)]
enum Region {
    /// The OSC window title the agent sets.
    Title,
    /// The recent bottom text of the pane.
    Screen,
}

/// One condition on a region's (lowercased) text. All strings are stored
/// lowercase.
enum Cond {
    /// The region contains at least one of these substrings.
    Any(Vec<String>),
    /// The region contains all of these substrings.
    All(Vec<String>),
    /// The region contains none of these substrings.
    Not(Vec<String>),
    /// The region starts with one of these values.
    StartsWith(Vec<String>),
    /// A line in the region starts with a spinner glyph — a braille cell
    /// (U+2800..=U+28FF, what most CLIs animate) or a moon phase (U+1F311..=
    /// U+1F318, Kimi's background-agent spinner). A running spinner means work.
    Spinner,
    /// A line starts with one of these branded prefixes and the next character
    /// is a spinner. Some agents keep their brand before the live state glyph
    /// in the OSC title, so the generic start-of-line spinner rule cannot see it.
    SpinnerAfterPrefix(Vec<String>),
    LastLine(Vec<String>),
    /// The last non-empty line, or the non-empty line above one trailing row,
    /// contains one of these substrings. A live menu footer can sit directly
    /// above a model-status row.
    LastTwoLines(Vec<String>),
    /// A line in the region has a shape that substrings cannot express.
    AnyLine(fn(&str) -> bool),
}

impl Cond {
    fn holds(&self, low: &str) -> bool {
        match self {
            Cond::Any(subs) => subs.iter().any(|s| low.contains(s)),
            Cond::All(subs) => subs.iter().all(|s| low.contains(s)),
            Cond::Not(subs) => !subs.iter().any(|s| low.contains(s)),
            Cond::StartsWith(prefixes) => prefixes.iter().any(|prefix| low.starts_with(prefix)),
            Cond::Spinner => low
                .lines()
                .any(|l| l.trim_start().chars().next().is_some_and(is_spinner_glyph)),
            Cond::SpinnerAfterPrefix(prefixes) => low.lines().any(|line| {
                let line = line.trim_start();
                prefixes.iter().any(|prefix| {
                    line.strip_prefix(prefix)
                        .and_then(|rest| rest.chars().next())
                        .is_some_and(is_spinner_glyph)
                })
            }),
            Cond::LastLine(subs) => low
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .is_some_and(|line| subs.iter().any(|s| line.contains(s))),
            Cond::LastTwoLines(subs) => low
                .lines()
                .rev()
                .filter(|line| !line.trim().is_empty())
                .take(2)
                .any(|line| subs.iter().any(|s| line.contains(s))),
            Cond::AnyLine(matches) => low.lines().any(matches),
        }
    }
}

/// A spinner glyph: a *non-blank* braille cell (the common animated spinner), a
/// moon phase (Kimi animates 🌑..🌘 for background agents), or a half-circle
/// (◐◑◒◓) — the busy spinner newer Claude Code builds animate instead of braille.
///
/// The braille range deliberately starts at `U+2801`, **excluding `U+2800`**
/// (Braille Pattern Blank). That codepoint is an invisible cell many TUIs use for
/// padding/indentation, and it is *not* Unicode whitespace, so `trim_start`
/// leaves it at the start of a line — which used to make an idle agent whose UI
/// pads a line with it read as a running spinner (stuck "working"). A real
/// animated spinner only ever shows non-blank frames, so this loses nothing. The
/// half-circle range is safe here because Claude's *done* line begins with a
/// different glyph (a star ✻), not a half-circle.
fn is_spinner_glyph(c: char) -> bool {
    ('\u{2801}'..='\u{28FF}').contains(&c)
        || ('\u{1F311}'..='\u{1F318}').contains(&c)
        || ('\u{25D0}'..='\u{25D3}').contains(&c)
}

/// A detection rule: `state` is chosen when every `cond` holds in `region`.
/// `agent` empty means it applies to every agent.
struct Rule {
    agent: String,
    state: State,
    priority: i32,
    region: Region,
    conds: Vec<Cond>,
}

/// The active detection set: which agents exist and how to recognise them
/// (`agents`), plus the state rules (`rules`). Both come from the built-ins
/// merged with `~/.luvus/manifests/*.toml`.
pub struct Manifests {
    rules: Vec<Rule>,
    agents: Vec<AgentIdent>,
}

/// Resolve a custom launch argv using the same built-in binary and interpreter
/// package identity rules as live process detection, without loading user
/// manifests or scanning processes.
pub(crate) fn builtin_agent_in_argv(argv: &[String]) -> Option<String> {
    Manifests {
        rules: Vec::new(),
        agents: builtin_agents(),
    }
    .agent_in_argv(argv)
}

#[cfg(test)]
std::thread_local! {
    static STATE_RULE_EVALUATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn state_rule_evaluations_for_test() -> usize {
    STATE_RULE_EVALUATIONS.with(std::cell::Cell::get)
}

impl Manifests {
    /// Just the compiled-in defaults (test helper; production uses `load`).
    #[cfg(test)]
    pub fn builtin() -> Manifests {
        Manifests {
            rules: builtin_rules(),
            agents: builtin_agents(),
        }
    }

    /// Built-in defaults plus every valid `*.toml` in `dir`. Malformed files are
    /// skipped (logged), never fatal, so a bad manifest can't break detection.
    pub fn load(dir: &Path) -> Manifests {
        let mut rules = builtin_rules();
        let mut agents = builtin_agents();
        // Official OTA manifests (`luvus server update-manifest`) live in a
        // `managed/` subdir, kept apart from the user's own `*.toml` so an update
        // never clobbers a hand-written rule. Load managed first, then the user's,
        // so equal-priority user rules can still override.
        let managed = load_dir(&dir.join("managed"));
        for mf in managed.into_iter().chain(load_dir(dir)) {
            mf.apply_identity(&mut agents);
            rules.extend(mf.into_rules());
        }
        Manifests { rules, agents }
    }

    /// Total detection rules in effect (built-in + managed + user), for the
    /// `manifest.reload` reply so a caller can confirm an update took.
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Stable, bounded discovery data for UHP administration.
    pub fn agent_names(&self) -> Vec<String> {
        self.agents.iter().map(|agent| agent.name.clone()).collect()
    }

    /// True if `name` is a recognised agent (not a plain shell). Drives whether
    /// a pane appears in the AGENTS list.
    pub fn is_agent(&self, name: &str) -> bool {
        let low = name.to_lowercase();
        self.agents.iter().any(|a| a.name == low)
    }

    /// True when `name` is any string Luvus uses to recognise an agent: the
    /// canonical id, a distinct executable, or an ambiguous alias. A program
    /// report can claim these without a process to back them up.
    pub(crate) fn identifies_agent(&self, name: &str) -> bool {
        self.agents.iter().any(|agent| {
            agent.name.eq_ignore_ascii_case(name)
                || agent
                    .distinct
                    .iter()
                    .any(|pattern| pattern.eq_ignore_ascii_case(name))
                || agent
                    .ambiguous
                    .iter()
                    .any(|pattern| pattern.eq_ignore_ascii_case(name))
        })
    }

    fn best_agent(&self, matches: impl Fn(&AgentIdent) -> bool) -> Option<&AgentIdent> {
        self.agents
            .iter()
            .enumerate()
            .filter(|(_, agent)| matches(agent))
            .max_by_key(|(index, agent)| (agent.overlap_priority, std::cmp::Reverse(*index)))
            .map(|(_, agent)| agent)
    }

    /// The highest-priority matching rule, optionally skipping blocked rules
    /// that match screen text (see [`transcript_cannot_block`]).
    fn evaluate_filtered(
        &self,
        agent: &str,
        regions: &Regions,
        skip_screen_blocked: bool,
    ) -> Option<RuleMatch> {
        #[cfg(test)]
        STATE_RULE_EVALUATIONS.with(|count| count.set(count.get() + 1));
        let mut best: Option<RuleMatch> = None;
        for r in &self.rules {
            if !(r.agent.is_empty() || r.agent == agent) {
                continue;
            }
            if skip_screen_blocked && r.state == State::Blocked && r.region == Region::Screen {
                continue;
            }
            let text = regions.get(r.region);
            if r.conds.iter().all(|c| c.holds(text))
                && best
                    .as_ref()
                    .is_none_or(|matched| r.priority >= matched.priority)
            {
                best = Some(RuleMatch {
                    state: r.state,
                    priority: r.priority,
                    region: r.region,
                });
            }
        }
        best
    }
}

struct RuleMatch {
    state: State,
    priority: i32,
    region: Region,
}

fn any(subs: &[&str]) -> Cond {
    Cond::Any(subs.iter().map(|s| s.to_lowercase()).collect())
}
fn all(subs: &[&str]) -> Cond {
    Cond::All(subs.iter().map(|s| s.to_lowercase()).collect())
}
fn starts_with(prefixes: &[&str]) -> Cond {
    Cond::StartsWith(prefixes.iter().map(|value| value.to_lowercase()).collect())
}
fn spinner_after_prefix(prefixes: &[&str]) -> Cond {
    Cond::SpinnerAfterPrefix(prefixes.iter().map(|value| value.to_lowercase()).collect())
}

/// How much of the live terminal grid must reach the rule engine. Most agents
/// keep state beside their bottom prompt, but fx can pin its transient activity
/// above a tall blank footer area. Expand only a confirmed fx pane so every
/// other pane retains the existing extraction cost and false-positive surface.
pub(crate) fn screen_rows(known_agent: &str, running: &[String], manifests: &Manifests) -> u16 {
    if known_agent.eq_ignore_ascii_case("fx") || manifests.process_has_agent(running, "fx") {
        40
    } else {
        14
    }
}

/// Claude, Codex, Hermes, Devin, Arc Studio, and Antigravity can place an
/// interaction above a tall blank footer. Keep their most recent non-empty
/// live rows without pulling in scrollback. For Codex this also keeps the
/// first-run sign-in chooser visible to prompt admission instead of mistaking
/// its blank footer for a composer; for Devin and Antigravity, the first-run
/// workspace-trust menu.
pub(crate) fn screen_uses_non_empty_rows(
    known_agent: &str,
    running: &[String],
    manifests: &Manifests,
) -> bool {
    known_agent.eq_ignore_ascii_case("claude")
        || manifests.process_has_agent(running, "claude")
        || known_agent.eq_ignore_ascii_case("arc-studio")
        || manifests.process_has_agent(running, "arc-studio")
        || known_agent.eq_ignore_ascii_case("codex")
        || manifests.process_has_agent(running, "codex")
        || known_agent.eq_ignore_ascii_case("hermes")
        || manifests.process_has_agent(running, "hermes")
        || known_agent.eq_ignore_ascii_case("devin")
        || manifests.process_has_agent(running, "devin")
        || known_agent.eq_ignore_ascii_case("antigravity")
        || manifests.process_has_agent(running, "antigravity")
        || known_agent.eq_ignore_ascii_case("command-code")
        || manifests.process_has_agent(running, "command-code")
}

/// Probe a blank bottom window for Arc Studio's full live banner only while
/// identity and process evidence are unavailable. Other unknown panes keep
/// the cheap bottom-row extraction and its existing false-positive boundary.
pub(crate) fn screen_text_for_detection(
    engine: &dyn VtEngine,
    rows: u16,
    non_empty_rows: bool,
    probe_arc_studio: bool,
) -> String {
    if non_empty_rows {
        return engine.detection_text_non_empty(rows);
    }
    let bottom = engine.detection_text(rows);
    if probe_arc_studio && bottom.trim().is_empty() {
        let probe = engine.detection_text_non_empty(rows);
        if arc_studio_banner(&probe.to_lowercase()) {
            return probe;
        }
    }
    bottom
}

/// The banner must contain both phrases on one row, not unrelated shell prose.
fn arc_studio_banner(lowercase_screen: &str) -> bool {
    lowercase_screen.lines().any(|line| {
        contains_agent_word(line, "arc studio") && contains_agent_word(line, "build onchain apps ·")
    })
}

/// The compiled-in default rules (generic first, then per-agent).
fn builtin_rules() -> Vec<Rule> {
    let gen = |state, priority, region, conds| Rule {
        agent: String::new(),
        state,
        priority,
        region,
        conds,
    };
    let per = |agent: &str, state, priority, region, conds| Rule {
        agent: agent.to_string(),
        state,
        priority,
        region,
        conds,
    };
    vec![
        // Generic: title confirmation, selection menus, permission prompts.
        gen(
            State::Blocked,
            330,
            Region::Title,
            vec![any(BLOCKED_TITLES)],
        ),
        gen(
            State::Blocked,
            320,
            Region::Screen,
            vec![all(&["enter to select", "esc to cancel"])],
        ),
        gen(
            State::Blocked,
            320,
            Region::Screen,
            vec![all(&["enter to confirm", "esc to cancel"])],
        ),
        gen(
            State::Blocked,
            320,
            Region::Screen,
            vec![all(&["enter select", "esc cancel"])],
        ),
        gen(
            State::Blocked,
            300,
            Region::Screen,
            vec![any(BLOCKED_PROMPTS)],
        ),
        // Generic: spinner, then bare interrupt hint.
        gen(State::Working, 120, Region::Title, vec![Cond::Spinner]),
        gen(State::Working, 110, Region::Screen, vec![Cond::Spinner]),
        gen(
            State::Working,
            100,
            Region::Screen,
            vec![any(WORKING_HINTS)],
        ),
        // Per-agent quirks.
        per(
            "gemini",
            State::Blocked,
            310,
            Region::Screen,
            vec![any(&["│ apply this change", "│ allow execution"])],
        ),
        per(
            "droid",
            State::Blocked,
            310,
            Region::Screen,
            vec![any(&["> yes, allow", "> no, cancel"])],
        ),
        per(
            "cursor",
            State::Working,
            105,
            Region::Screen,
            vec![any(&["ctrl+c to stop"])],
        ),
        // Command Code starts every answer with `⠶` and never animates a braille
        // cell, so the generic spinner rule would read an old answer as work.
        // `✻ Worked for Ns` is printed only when no turn is running, but not for
        // a turn under a second or a resumed session.
        per(
            "command-code",
            State::Idle,
            115,
            Region::Screen,
            vec![
                any(&["⠶ ", "✻ worked for"]),
                Cond::Not(vec!["esc to interrupt".to_string()]),
            ],
        ),
        // Its running turn has a status line of its own, which drops the
        // interrupt hint under 72 columns.
        per(
            "command-code",
            State::Working,
            116,
            Region::Screen,
            vec![Cond::AnyLine(crate::agent::command_code::is_busy_line)],
        ),
        per(
            "command-code",
            State::Blocked,
            310,
            Region::Screen,
            vec![
                Cond::LastTwoLines(vec!["enter select".to_string()]),
                Cond::LastTwoLines(vec!["to bypass all permissions".to_string()]),
            ],
        ),
        // OMP publishes its state in the OSC title as `π <state> label`.
        // Current builds use `:` while working, `!` for attention, and `>` for
        // the user's turn. Older builds animated a braille spinner after `π `
        // instead of `:`; keep that form so both contracts classify.
        //
        // On some Windows ConPTY paths the brand glyph arrives as U+87FA
        // (UTF-8 E8 9F BA) instead of Greek pi U+03C0. Live inventory on this
        // host shows that consistently while ASCII state markers stay intact,
        // so match both brand codepoints until the title encoding path is fixed.
        // Scope the rules to OMP: the generic spinner rule requires a
        // line-leading spinner, and weakening it would create false positives
        // for ordinary branded titles. The explicit idle title outranks
        // retained screen activity but not a live confirmation panel.
        per(
            "omp",
            State::Blocked,
            325,
            Region::Title,
            vec![starts_with(&["π !", "\u{87FA} !"])],
        ),
        per(
            "omp",
            State::Working,
            125,
            Region::Title,
            vec![starts_with(&["π :", "\u{87FA} :"])],
        ),
        per(
            "omp",
            State::Working,
            124,
            Region::Title,
            vec![spinner_after_prefix(&["π ", "\u{87FA} "])],
        ),
        per(
            "omp",
            State::Idle,
            210,
            Region::Title,
            vec![starts_with(&["π >", "\u{87FA} >"])],
        ),
        // fx suppresses its activity row while it needs user input. Its
        // narrowest approval and question hints retain these paired controls,
        // so they remain reliable even in a small pane.
        per(
            "fx",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["enter confirm", "esc cancel"])],
        ),
        per(
            "fx",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["enter answer", "esc cancel"])],
        ),
        per(
            "fx",
            State::Blocked,
            325,
            Region::Screen,
            vec![any(&["permission needed ·", "needs permission"])],
        ),
        // Native fx activity rows. Match stable UI copy rather than raw PTY
        // traffic: fx probes terminal capabilities while idle, so recent bytes
        // alone are not evidence that the model is working.
        per(
            "fx",
            State::Working,
            125,
            Region::Screen,
            vec![any(&["• thinking", "retrying request in"])],
        ),
        per(
            "fx",
            State::Working,
            120,
            Region::Screen,
            vec![any(&[
                "listing |",
                "reading |",
                "writing |",
                "editing |",
                "running |",
                "delegating |",
                "opening |",
            ])],
        ),
        per(
            "fx",
            State::Working,
            120,
            Region::Screen,
            vec![all(&["• (", "↑", "↓"])],
        ),
        // Streamed response rows intentionally have no bullet or verb. The
        // live token counter is active only while the idle input rail is absent;
        // requiring both prevents a completed turn's retained counter from
        // pinning fx to Working at its prompt.
        per(
            "fx",
            State::Working,
            115,
            Region::Screen,
            vec![all(&["(↑", "↓"]), Cond::Not(vec!["┃".to_string()])],
        ),
        // Newer Claude Code dropped the "esc to interrupt" hint and animates a
        // non-braille spinner (✢/✻/✳), so the generic working rules miss it and
        // the pane read as idle while generating. Its live line is
        // "✢ Inferring… (12s · ↓ 3.2k tokens)", the streaming token counter of
        // its **built-in** spinner (not the user-customizable statusLine). Match
        // `↓ ` AND `tokens)` together, so a custom statusLine that happens to
        // contain one of them (e.g. `↓3` git state) can't false-trigger working.
        // The done line ("✻ Cogitated for 18s") has neither, so it stays idle,
        // and the glyph is deliberately *not* added to `is_spinner_glyph`: the
        // same ✻ appears in the done state and would misread it as working.
        per(
            "claude",
            State::Working,
            115,
            Region::Screen,
            vec![all(&["↓ ", "tokens)"])],
        ),
        // Kimi's approval panel (permission prompt) shows the footer
        // "↑/↓ select · N choose · ↵ confirm" while it waits — a very specific
        // three-word combination, so it can't be mistaken for the spinner that
        // was on screen a moment earlier.
        per(
            "kimi",
            State::Blocked,
            310,
            Region::Screen,
            vec![all(&["select", "choose", "confirm"])],
        ),
        // Grok Build's permission card (docs/35) always shows the two persistent
        // option labels "Always allow" + "Never allow" together, for every tool
        // (command, edit, MCP call). That pair is unmistakable and catches an
        // "Allow Edit?" the generic prompt list would miss.
        per(
            "grok",
            State::Blocked,
            315,
            Region::Screen,
            vec![all(&["always allow", "never allow"])],
        ),
        // Its bash-command card carries a distinct reject affordance.
        per(
            "grok",
            State::Blocked,
            315,
            Region::Screen,
            vec![any(&["no, reject (type to add feedback)"])],
        ),
        // Grok's busy footer is `Ctrl+c:cancel` (its own punctuation, not the
        // generic "ctrl+c to interrupt"), so give it a per-agent working hint.
        per(
            "grok",
            State::Working,
            105,
            Region::Screen,
            vec![any(&["ctrl+c:cancel"])],
        ),
        // While a subagent is running, Grok replaces that footer entirely with
        // "1 subagent still running - send a message to interrupt", so the rule
        // above stops matching and the pane reads Idle for however long the
        // subagent takes - minutes, in practice. Same reasoning as WORKING_HINTS:
        // an invitation to interrupt only exists while there is something to
        // interrupt.
        per(
            "grok",
            State::Working,
            105,
            Region::Screen,
            vec![any(&["send a message to interrupt"])],
        ),
        // Hermes publishes compact OSC-title state markers. The explicit idle
        // marker outranks retained working text from the completed turn, while
        // visible confirmation panels still outrank both title states.
        per(
            "hermes",
            State::Blocked,
            325,
            Region::Title,
            vec![starts_with(&["⚠"])],
        ),
        per(
            "hermes",
            State::Working,
            125,
            Region::Title,
            vec![starts_with(&["⏳"])],
        ),
        per(
            "hermes",
            State::Idle,
            210,
            Region::Title,
            vec![starts_with(&["✓"])],
        ),
        // Require both a Hermes interaction label and its controls. Matching
        // either half alone would turn ordinary transcript prose into a false
        // blocked state.
        per(
            "hermes",
            State::Blocked,
            315,
            Region::Screen,
            vec![
                any(&["dangerous", "approval", "allow once", "1. allow"]),
                any(&[
                    "enter confirm",
                    "enter to confirm",
                    "↑/↓ to select",
                    "show full command",
                ]),
            ],
        ),
        per(
            "hermes",
            State::Blocked,
            315,
            Region::Screen,
            vec![
                any(&[
                    "hermes needs your",
                    "type your answer",
                    "other (type",
                    "ask ",
                ]),
                any(&[
                    "enter confirm",
                    "enter to confirm",
                    "enter send",
                    "press enter",
                    "↑/↓ select",
                    "↑/↓ to select",
                    "other (type",
                ]),
            ],
        ),
        per(
            "hermes",
            State::Blocked,
            315,
            Region::Screen,
            vec![
                any(&["approve once", "start a new session", "keep going"]),
                any(&[
                    "cancel",
                    "enter to confirm",
                    "enter confirm",
                    "type 1/2/3",
                    "y/n quick",
                ]),
            ],
        ),
        per(
            "hermes",
            State::Blocked,
            315,
            Region::Screen,
            vec![
                any(&["sudo password", "skill setup", "🔑"]),
                any(&["password", "press enter", "enter confirm", "for "]),
            ],
        ),
        per(
            "hermes",
            State::Working,
            125,
            Region::Screen,
            vec![any(&[
                "msg=interrupt",
                "ctrl+c cancel",
                "ctrl+c to interrupt",
            ])],
        ),
        // Muse question, trust, and approval overlays. These paired controls
        // outrank its generic `esc to interrupt` working hint, including the
        // multi-select question UI that deliberately retains that phrase.
        per(
            "muse",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["enter to select", "tab for an optional note"])],
        ),
        per(
            "muse",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["enter to toggle", "esc to interrupt"])],
        ),
        per(
            "muse",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["do you trust this workspace?", "trust and continue"])],
        ),
        per(
            "muse",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&[
                "allow this stage once",
                "always allow in this workspace",
            ])],
        ),
        per(
            "muse",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["allow once", "allow for this session"])],
        ),
        per(
            "muse",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["yes, proceed", "yes, don't ask again this session"])],
        ),
        // Arc Studio's live question picker uses this navigation footer. It
        // may remain visible beside the generic working interrupt hint, so
        // the question must win over the working rule.
        per(
            "arc-studio",
            State::Blocked,
            325,
            Region::Screen,
            vec![all(&["↑/↓ move", "esc to"])],
        ),
        per(
            "arc-studio",
            State::Blocked,
            315,
            Region::Screen,
            vec![all(&["not logged in yet", "press enter"])],
        ),
        // Devin's first-run workspace-trust screen is a numbered menu without
        // the generic paired enter/esc controls, worded both "…authors of this
        // directory?" and "…authors of <dir>?". Match the shared stem together
        // with its exit label, so transcript prose cannot fake it.
        per(
            "devin",
            State::Blocked,
            310,
            Region::Screen,
            vec![all(&["trust the authors of", "no, exit"])],
        ),
        // Devin says "esc again to interrupt" (or "esc twice…") while it
        // generates. Neither phrase contains a generic WORKING_HINT, so without
        // this rule the pane reads as working only while a spinner frame
        // happens to lead a line.
        per(
            "devin",
            State::Working,
            105,
            Region::Screen,
            vec![any(&["esc again to interrupt", "esc twice to interrupt"])],
        ),
        per(
            "codex",
            State::Blocked,
            310,
            Region::Screen,
            vec![
                all(&["trust this folder?", "trust and continue"]),
                Cond::LastLine(vec!["enter continue".to_string()]),
            ],
        ),
        // Antigravity's first-run workspace-trust screen ends on
        // "↑/↓ Navigate · enter Confirm", sometimes with one model-status row
        // after it. The footer has to be one of those last rows. The same
        // menu text above the composer ends on the composer.
        per(
            "antigravity",
            State::Blocked,
            310,
            Region::Screen,
            vec![
                all(&[
                    "do you trust the contents of this project?",
                    "yes, i trust this folder",
                    "enter confirm",
                ]),
                Cond::LastTwoLines(vec!["enter confirm".to_string()]),
            ],
        ),
    ]
}

// ── user manifests (TOML) ────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ManifestFile {
    /// Which agent these rules apply to; `"generic"` (default) means all.
    #[serde(default = "default_generic")]
    agent: String,
    #[serde(default)]
    rule: Vec<RuleSpec>,
    /// How to *recognise* this agent (docs/07). Absent means "leave identity
    /// alone and only add state rules", which is what most manifests want.
    #[serde(default)]
    identity: Option<IdentitySpec>,
}

/// Identity patterns for one agent. Matched as whole words; see
/// [`contains_agent_word`] for why the two lists are not interchangeable.
#[derive(Deserialize)]
struct IdentitySpec {
    /// Distinctive enough to trust anywhere, pane output included.
    #[serde(default)]
    distinct: Vec<String>,
    /// Also an ordinary word, so trusted only in the spawned command or the
    /// agent's own OSC title.
    #[serde(default)]
    ambiguous: Vec<String>,
    /// Replace the built-in patterns instead of adding to them. Needed to
    /// *remove* a default, e.g. dropping `cursor` so only `cursor-agent` counts.
    #[serde(default)]
    replace: bool,
}

#[derive(Deserialize)]
struct RuleSpec {
    /// `working` | `blocked` | `idle`.
    state: String,
    #[serde(default)]
    priority: i32,
    /// `screen` (default) | `title`.
    #[serde(default = "default_screen")]
    region: String,
    /// The region must contain at least one of these.
    #[serde(default)]
    any: Vec<String>,
    /// The region must contain all of these.
    #[serde(default)]
    all: Vec<String>,
    /// The region must contain none of these.
    #[serde(default)]
    not: Vec<String>,
    /// The region must show a running spinner glyph.
    #[serde(default)]
    spinner: bool,
}

fn default_generic() -> String {
    "generic".to_string()
}
fn default_screen() -> String {
    "screen".to_string()
}

/// Whether `s` parses as a detection manifest, so `server update-manifest` can
/// reject a garbled download before writing it into the managed dir.
pub(crate) fn manifest_parses(s: &str) -> bool {
    toml::from_str::<ManifestFile>(s).is_ok()
}

fn load_dir(dir: &Path) -> Vec<ManifestFile> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    // Sorted so a merge is deterministic across machines (read_dir order is not).
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    paths.sort();
    for path in paths {
        let parsed = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| toml::from_str::<ManifestFile>(&s).ok());
        match parsed {
            Some(mf) => out.push(mf),
            None => eprintln!(
                "luvus: skipping invalid detection manifest {}",
                path.display()
            ),
        }
    }
    out
}

impl ManifestFile {
    /// Merge this file's `[identity]` into the live registry. A manifest may
    /// refine a built-in agent or introduce one luvus has never heard of, so
    /// detection can follow a new CLI without waiting for a release.
    fn apply_identity(&self, agents: &mut Vec<AgentIdent>) {
        let Some(id) = &self.identity else { return };
        if self.agent.eq_ignore_ascii_case("generic") {
            return; // identity is meaningless without an agent to attach it to
        }
        let name = self.agent.to_lowercase();
        let lc = |v: &Vec<String>| v.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>();
        let entry = match agents.iter_mut().find(|a| a.name == name) {
            Some(e) => e,
            None => {
                // Start empty: seeding the name into `distinct` here would
                // silently outrank a manifest that deliberately declared that
                // same name `ambiguous`. The name-as-default is applied below,
                // and only when the manifest supplied no patterns at all.
                agents.push(AgentIdent {
                    name: name.clone(),
                    distinct: Vec::new(),
                    ambiguous: Vec::new(),
                    binary_matcher: None,
                    argv_script: None,
                    interpreter_packages: Vec::new(),
                    interpreter_scripts: Vec::new(),
                    overlap_priority: 0,
                });
                agents.last_mut().expect("just pushed")
            }
        };
        if id.replace {
            entry.distinct.clear();
            entry.ambiguous.clear();
            entry.binary_matcher = None;
            entry.argv_script = None;
            entry.interpreter_packages.clear();
            entry.interpreter_scripts.clear();
        }
        entry.distinct.extend(lc(&id.distinct));
        entry.ambiguous.extend(lc(&id.ambiguous));
        entry.distinct.dedup();
        entry.ambiguous.dedup();
        // An agent with no pattern at all could never be matched, so fall back
        // to its own name rather than registering something inert.
        if entry.distinct.is_empty() && entry.ambiguous.is_empty() {
            entry.distinct.push(name);
        }
    }

    fn into_rules(self) -> Vec<Rule> {
        let agent = if self.agent.eq_ignore_ascii_case("generic") {
            String::new()
        } else {
            self.agent.to_lowercase()
        };
        self.rule
            .into_iter()
            .filter_map(|spec| spec.into_rule(&agent))
            .collect()
    }
}

impl RuleSpec {
    fn into_rule(self, agent: &str) -> Option<Rule> {
        let state = match self.state.to_lowercase().as_str() {
            "working" => State::Working,
            "blocked" => State::Blocked,
            "idle" => State::Idle,
            "done" => State::Done,
            _ => return None, // unknown state → skip this rule
        };
        let region = match self.region.to_lowercase().as_str() {
            "title" => Region::Title,
            "screen" => Region::Screen,
            _ => return None,
        };
        let lc = |v: Vec<String>| v.into_iter().map(|s| s.to_lowercase()).collect::<Vec<_>>();
        let mut conds = Vec::new();
        if !self.any.is_empty() {
            conds.push(Cond::Any(lc(self.any)));
        }
        if !self.all.is_empty() {
            conds.push(Cond::All(lc(self.all)));
        }
        if !self.not.is_empty() {
            conds.push(Cond::Not(lc(self.not)));
        }
        if self.spinner {
            conds.push(Cond::Spinner);
        }
        if conds.is_empty() {
            return None; // a rule with no condition would match everything → skip
        }
        Some(Rule {
            agent: agent.to_string(),
            state,
            priority: self.priority,
            region,
            conds,
        })
    }
}

// ── public API ──────────────────────────────────────────────────────────────

/// Result of classifying a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptEvidence {
    Unknown,
    Ready,
    Blocked,
}

pub struct Detection {
    pub state: State,
    pub agent: String,
    /// Raw, non-debounced prompt-surface evidence from this screen.
    pub(crate) prompt_evidence: PromptEvidence,
    /// Where identity came from. Stable, machine-readable values are exposed by
    /// `agent.explain`; no consumer needs to reverse-engineer detection order.
    pub identity_source: &'static str,
    /// Why the state was chosen. A manifest match includes its region/priority;
    /// otherwise this names the deliberately conservative fallback.
    pub state_source: &'static str,
    pub rule_priority: Option<i32>,
    pub rule_region: Option<&'static str>,
}

/// The recent-screen and title regions, lowercased once for matching.
struct Regions {
    screen: String,
    title: String,
}

impl Regions {
    fn get(&self, r: Region) -> &str {
        match r {
            Region::Title => &self.title,
            Region::Screen => &self.screen,
        }
    }
}

/// [`classify_with_composer`] without an input-box probe.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn classify(
    title: Option<&str>,
    bottom: &str,
    recent_activity: bool,
    recent_input: bool,
    base_command: &str,
    known_agent: &str,
    // `running`: command lines actually live in the pane (docs/07). Ground
    // truth when available; `&[]` means "could not tell" (Windows, remote, `ps`
    // failed), never "nothing is running".
    running: &[String],
    manifests: &Manifests,
) -> Detection {
    classify_with_composer(
        title,
        bottom,
        recent_activity,
        recent_input,
        base_command,
        known_agent,
        running,
        manifests,
        None,
    )
}

/// Claude Code's menus, permission prompts, and plan approvals replace its
/// input box. While the live input box is on screen (`live_composer`, from
/// [`live_composer_ready`]), Claude is at its prompt, so blocked phrases found
/// in the screen text belong to the transcript above it, such as a diff of a
/// page whose UI says "Enter to select · Esc to cancel", and are not a menu.
fn transcript_cannot_block(agent: &str, live_composer: Option<bool>) -> bool {
    agent.eq_ignore_ascii_case("claude") && live_composer == Some(true)
}

/// Glyphs that start Claude Code's status line at column 0: its animated busy
/// spinner and the `✻ Worked for …` line it leaves when a turn ends.
const CLAUDE_STATUS_GLYPHS: &[char] = &['·', '✢', '✳', '✶', '✻', '✽', '*', '◐', '◑', '◒', '◓'];

/// The part of a Claude screen that describes its state once its live input
/// box is confirmed: the status line, when shown, through the input box and
/// the rows below it. Transcript output above the status line (tool results,
/// diffs, `!` command output) is left out, so words like "esc to cancel" in it
/// cannot read as a working hint either. `None` when no input box is found in
/// the text, leaving the whole screen in use.
fn claude_live_screen(screen: &str) -> Option<&str> {
    let lines: Vec<&str> = screen.lines().collect();
    let is_rail = |line: &str| {
        let line = line.trim();
        !line.is_empty() && line.chars().all(|c| c == '─')
    };
    let is_prompt = |line: &str| line.chars().take(3).any(|c| matches!(c, '❯' | '>'));
    let rail = (0..lines.len().saturating_sub(1))
        .rev()
        .find(|&i| is_rail(lines[i]) && is_prompt(lines[i + 1]))?;
    // Claude's status block is its status line followed only by indented
    // detail (tips, to-dos). A column-0 line nearer the input box is
    // conversation, so nothing above it can be the live status line.
    let mut start = rail;
    for i in (0..rail).rev() {
        let line = lines[i];
        if is_claude_status_line(line) {
            start = i;
            break;
        }
        if !line.starts_with(char::is_whitespace) {
            break;
        }
    }
    let offset: usize = lines[..start].iter().map(|line| line.len() + 1).sum();
    screen.get(offset..)
}

/// Whether `line` has the shape of Claude's status line: a status or braille
/// spinner glyph and a space, then either a busy verb with an ellipsis
/// (`✢ Inferring… (12s …)`, `⠹ Thinking… (esc to interrupt)`) or a finished
/// turn (`✻ Worked for 11s · done 7:27 AM`). A conversation line that merely
/// starts with `*` or `·`, like `* Esc to cancel`, is neither.
fn is_claude_status_line(line: &str) -> bool {
    let mut chars = line.trim_start().chars();
    if !chars
        .next()
        .is_some_and(|c| CLAUDE_STATUS_GLYPHS.contains(&c) || is_spinner_glyph(c))
        || chars.next() != Some(' ')
    {
        return false;
    }
    let mut words = chars.as_str().split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    let busy = first.ends_with('…');
    let done = first.chars().all(char::is_alphabetic)
        && words.next() == Some("for")
        && words
            .next()
            .is_some_and(|time| time.starts_with(|c: char| c.is_ascii_digit()));
    busy || done
}

/// Resolve identity independently of screen-state rules. A successful process
/// scan is decisive; text is used only where process evidence is unavailable.
pub(crate) fn identity(
    title: Option<&str>,
    bottom: &str,
    base_command: &str,
    known_agent: &str,
    running: &[String],
    manifests: &Manifests,
) -> (String, &'static str) {
    if running.is_empty() {
        text_identity(
            title,
            &bottom.to_lowercase(),
            base_command,
            known_agent,
            manifests,
        )
    } else {
        manifests
            .agent_in_processes(running)
            .map(|agent| (agent, "process_tree"))
            .unwrap_or_else(|| (base_command.to_string(), "command_fallback"))
    }
}

fn text_identity(
    title: Option<&str>,
    lowercase_bottom: &str,
    base_command: &str,
    known_agent: &str,
    manifests: &Manifests,
) -> (String, &'static str) {
    manifests
        .detect_agent(title, lowercase_bottom, base_command)
        .or_else(|| {
            manifests
                .is_agent(known_agent)
                .then(|| (known_agent.to_string(), "prior_identity"))
        })
        .unwrap_or_else(|| (base_command.to_string(), "command_fallback"))
}

/// Classify a pane from its title, bottom-buffer text, whether it produced
/// output recently, whether the user typed into it recently, and the active
/// rule set. `base_command` is the spawned program, used as a fallback label.
/// `live_composer` is the pane's live input-box probe, when one was taken.
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_with_composer(
    title: Option<&str>,
    bottom: &str,
    recent_activity: bool,
    recent_input: bool,
    base_command: &str,
    known_agent: &str,
    running: &[String],
    manifests: &Manifests,
    live_composer: Option<bool>,
) -> Detection {
    let regions = Regions {
        screen: bottom.to_lowercase(),
        title: title.map(|t| t.to_lowercase()).unwrap_or_default(),
    };
    // Identity has two regimes, and which one applies is decided by whether we
    // could see the pane's processes at all.
    //
    // `running` non-empty means the scan worked, so it is the *whole* answer: an
    // agent is a program, and a pane that is not running one is a plain shell no
    // matter what it prints. Letting text vote here is what put "amp" and "kiro"
    // in the sidebar for panes running neither.
    //
    // `running` empty means we could not tell (Windows, a remote pane, `ps`
    // failed, or the pane has no child yet). Only then do the text heuristics
    // run — including `known_agent` stickiness, which covers the frames where an
    // agent's UI does not print its own name (Claude Code's bottom rows are a
    // prompt box and a model label, so a repaint would otherwise resolve to the
    // bare shell and read its own redraw as work).
    let (agent, identity_source) = if running.is_empty() {
        text_identity(title, &regions.screen, base_command, known_agent, manifests)
    } else {
        identity(title, bottom, base_command, known_agent, running, manifests)
    };

    // A recognised agent is *working* only on positive evidence — a spinner or
    // an on-screen generating hint matched by a rule. Its output alone proves
    // nothing: a launching CLI prints a whole welcome screen while completely
    // idle, so no rule match means Idle. Plain shells have no markers to match,
    // so they keep the activity fallback (which powers `wait` on ordinary
    // commands), gated so typing echo isn't misread as output.
    let fallback = if !manifests.is_agent(&agent) && recent_activity && !recent_input {
        State::Working
    } else {
        State::Idle
    };
    let live = transcript_cannot_block(&agent, live_composer);
    let live_regions;
    let state_regions = match live.then(|| claude_live_screen(bottom)).flatten() {
        Some(screen) => {
            live_regions = Regions {
                screen: screen.to_lowercase(),
                title: regions.title.clone(),
            };
            &live_regions
        }
        None => &regions,
    };
    let matched = manifests.evaluate_filtered(&agent, state_regions, live);
    let (state, state_source, rule_priority, rule_region, prompt_blocked) = match matched {
        Some(rule) => (
            rule.state,
            "manifest_rule",
            Some(rule.priority),
            Some(match rule.region {
                Region::Title => "title",
                Region::Screen => "screen",
            }),
            rule.state == State::Blocked,
        ),
        None if fallback == State::Working => (fallback, "shell_activity", None, None, false),
        None => (fallback, "no_positive_state_evidence", None, None, false),
    };

    // A missing blocked rule is not positive evidence of an input box. Only
    // agent-specific live composer probes can promote Unknown to Ready.
    let prompt_evidence = if prompt_blocked {
        PromptEvidence::Blocked
    } else {
        PromptEvidence::Unknown
    };
    Detection {
        state,
        agent,
        prompt_evidence,
        identity_source,
        state_source,
        rule_priority,
        rule_region,
    }
}

/// These agents can be identified before their startup chooser or composer
/// exists. Keep prompt admission closed until the live screen proves readiness.
pub(crate) fn prompt_requires_positive_evidence(agent: &str) -> bool {
    agent.eq_ignore_ascii_case("codex")
        || agent.eq_ignore_ascii_case("claude")
        || agent.eq_ignore_ascii_case("opencode")
}

/// Probe composer geometry only for agents requiring positive evidence.
pub(crate) fn live_composer_ready(
    agent: &str,
    engine: &dyn VtEngine,
    claude_semantic_ready: bool,
) -> Option<bool> {
    if agent.eq_ignore_ascii_case("codex") {
        Some(engine.codex_composer_region().is_some())
    } else if agent.eq_ignore_ascii_case("claude") {
        Some(match engine.claude_composer_evidence() {
            crate::terminal::vt::ClaudeComposerEvidence::Absent => false,
            crate::terminal::vt::ClaudeComposerEvidence::Ready => true,
            crate::terminal::vt::ClaudeComposerEvidence::Ambiguous => claude_semantic_ready,
        })
    } else if agent.eq_ignore_ascii_case("opencode") {
        Some(engine.opencode_composer_ready())
    } else {
        None
    }
}

/// Re-evaluate raw prompt readiness from the current bounded screen. This
/// deliberately reuses manifest state rules instead of teaching API dispatch
/// about individual agents, and runs only when output changed after the normal
/// detection pass.
#[cfg(test)]
pub(crate) fn prompt_evidence(
    title: Option<&str>,
    bottom: &str,
    agent: &str,
    manifests: &Manifests,
) -> PromptEvidence {
    prompt_evidence_with_composer(title, bottom, agent, manifests, None)
}

/// [`prompt_evidence`] with the pane's live input-box probe, when one was taken.
pub(crate) fn prompt_evidence_with_composer(
    title: Option<&str>,
    bottom: &str,
    agent: &str,
    manifests: &Manifests,
    live_composer: Option<bool>,
) -> PromptEvidence {
    let agent = agent.to_lowercase();
    let live = transcript_cannot_block(&agent, live_composer);
    let screen = live
        .then(|| claude_live_screen(bottom))
        .flatten()
        .unwrap_or(bottom);
    let regions = Regions {
        screen: screen.to_lowercase(),
        title: title.map(str::to_lowercase).unwrap_or_default(),
    };
    let blocked = manifests
        .evaluate_filtered(&agent, &regions, live)
        .is_some_and(|rule| rule.state == State::Blocked);
    if blocked {
        PromptEvidence::Blocked
    } else {
        PromptEvidence::Unknown
    }
}

/// Name the agent running in a pane, in decreasing order of how deliberate the
/// evidence is: the command the pane was spawned with, then the OSC title the
/// agent sets for itself, then — for distinctive names only — its output.
impl Manifests {
    /// Name the agent from the pane's **running processes** -- the only signal
    /// that is ground truth rather than inference. An agent is a program, not a
    /// word on a screen, so this outranks every text heuristic: a pane merely
    /// *printing* "claude" is not running claude.
    ///
    /// Both pattern classes apply, because a command line is as deliberate as
    /// it gets. Matching is per-argv-token against the bare binary name, so
    /// `/opt/homebrew/bin/amp` counts while `--example` never can.
    pub(crate) fn agent_in_processes(&self, running: &[String]) -> Option<String> {
        running
            .iter()
            .find_map(|cmd| self.agent_in_process_command(cmd))
    }

    /// Whether one specific agent is still present anywhere in the pane's
    /// process tree. Lifecycle detection needs the targeted form: an agent may
    /// itself launch another recognised agent as a child, and that must not make
    /// its own process look absent.
    pub(crate) fn process_has_agent(&self, running: &[String], agent: &str) -> bool {
        running
            .iter()
            .any(|cmd| self.agent_in_process_command(cmd).as_deref() == Some(agent))
    }

    fn agent_in_process_command(&self, cmd: &str) -> Option<String> {
        let low = cmd.to_lowercase();
        let tokens = Self::command_tokens(&low);
        self.agent_in_lowercase_argv(&tokens)
    }

    pub(crate) fn agent_in_argv(&self, argv: &[String]) -> Option<String> {
        let lowercase: Vec<String> = argv.iter().map(|arg| arg.to_lowercase()).collect();
        self.agent_in_lowercase_argv(&lowercase)
    }

    fn agent_in_lowercase_argv(&self, argv: &[String]) -> Option<String> {
        let tokens = unwrap_leading_env(argv);
        let (first, rest) = tokens.split_first()?;
        let first = binary_name(first);
        if let Some(a) = self.match_binary(first) {
            return Some(a);
        }
        // Several agents ship as a script run by an interpreter, so argv[0]
        // is `node` / `python` and the real name is the script slot. Nothing
        // later counts -- `cargo test --example amp` must not resolve to amp.
        if is_interpreter(first) {
            if let Some(i) = interpreter_script_slot(rest) {
                if let Some(name) = self.match_interpreter_script(first, i, &rest[i]) {
                    return Some(name);
                }
            }
        }
        self.match_argv_script(tokens).map(|(name, _slot)| name)
    }

    /// The launch flags an agent pane was started with: the argv tokens **after**
    /// the agent's own token in its command line, in original case (docs/62).
    /// Mirrors `agent_in_processes` -- the same per-token binary match and the
    /// same interpreter unwrap (`node .../cli.js --flag`) -- but returns the tail
    /// for the requested agent instead of a name. `None` when no running command
    /// line belongs to that agent, so a pane luvus cannot pin to it captures
    /// nothing rather than guessing.
    pub fn launch_args_for(&self, running: &[String], agent: &str) -> Option<Vec<String>> {
        for cmd in running {
            let tokens = Self::command_tokens(cmd);
            let tokens = unwrap_leading_env(&tokens);
            let Some((first, rest)) = tokens.split_first() else {
                continue;
            };
            let first_low = first.to_lowercase();
            if self.match_binary(binary_name(&first_low)).as_deref() == Some(agent) {
                return Some(rest.iter().map(|s| s.to_string()).collect());
            }
            // Interpreter form: the agent token is the script slot, and nothing
            // before it is a launch flag.
            if is_interpreter(binary_name(&first_low)) {
                if let Some(i) = interpreter_script_slot(rest) {
                    let t_low = rest[i].to_lowercase();
                    if self
                        .match_interpreter_script(binary_name(&first_low), i, &t_low)
                        .as_deref()
                        == Some(agent)
                    {
                        return Some(rest[(i + 1)..].iter().map(|s| s.to_string()).collect());
                    }
                }
            }
            if self
                .agents
                .iter()
                .any(|candidate| candidate.argv_script.is_some())
            {
                let argv_low: Vec<String> = std::iter::once(first_low.clone())
                    .chain(rest.iter().map(|arg| arg.to_lowercase()))
                    .collect();
                if let Some((name, slot)) = self.match_argv_script(&argv_low) {
                    if name == agent {
                        let argv = std::iter::once(first).chain(rest.iter());
                        return Some(argv.skip(slot + 1).map(|s| s.to_string()).collect());
                    }
                }
            }
        }
        None
    }

    /// Split a process command line into argv-like tokens, retaining spaces
    /// inside quoted paths such as `"C:\\Program Files\\nodejs\\node.exe"`.
    /// Apply the Windows backslash-before-quote rules so escaped quotes and
    /// trailing backslashes survive when launch arguments are replayed.
    fn command_tokens(command: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut token = String::new();
        let mut quoted = false;
        let mut token_started = false;
        let mut characters = command.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                '\\' => {
                    let mut backslashes = 1;
                    while characters.peek().copied() == Some('\\') {
                        characters.next();
                        backslashes += 1;
                    }
                    token_started = true;
                    if characters.peek().copied() == Some('"') {
                        characters.next();
                        for _ in 0..backslashes / 2 {
                            token.push('\\');
                        }
                        if backslashes % 2 == 1 {
                            token.push('"');
                        } else {
                            quoted = !quoted;
                        }
                    } else {
                        for _ in 0..backslashes {
                            token.push('\\');
                        }
                    }
                }
                '"' => {
                    quoted = !quoted;
                    token_started = true;
                }
                character if character.is_whitespace() && !quoted => {
                    if token_started {
                        tokens.push(std::mem::take(&mut token));
                        token_started = false;
                    }
                }
                character => {
                    token.push(character);
                    token_started = true;
                }
            }
        }
        if token_started {
            tokens.push(token);
        }
        tokens
    }

    /// Match an interpreter's script slot by basename or by its npm package.
    /// Scoped package identity is checked before the basename because OMP and
    /// Pi intentionally ship the same `pi-coding-agent` package name under
    /// different owners.
    fn match_interpreter_script(&self, runtime: &str, slot: usize, token: &str) -> Option<String> {
        let normalized = token.to_lowercase().replace('\\', "/");
        let segments: Vec<&str> = normalized.split('/').collect();
        let script = strip_script_extension(segments.last().copied()?);
        let package = segments
            .iter()
            .rposition(|segment| *segment == "node_modules")
            .and_then(|node_modules| {
                let first = segments.get(node_modules + 1).copied()?;
                if first.starts_with('@') {
                    let basename = segments.get(node_modules + 2).copied()?;
                    Some((format!("{first}/{basename}"), basename))
                } else {
                    Some((first.to_string(), first))
                }
            });

        package
            .as_ref()
            .and_then(|(package, _)| {
                self.best_agent(|agent| {
                    agent
                        .interpreter_packages
                        .iter()
                        .any(|pattern| pattern == package)
                })
            })
            .map(|agent| agent.name.clone())
            .or_else(|| self.match_binary(binary_name(token)))
            .or_else(|| {
                self.best_agent(|agent| agent.all().any(|pattern| pattern == script))
                    .map(|agent| agent.name.clone())
            })
            .or_else(|| {
                let (_, basename) = package.as_ref()?;
                self.best_agent(|agent| agent.distinct.iter().any(|pattern| pattern == basename))
                    .map(|agent| agent.name.clone())
            })
            .or_else(|| {
                (slot == 0
                    && normalized.contains('/')
                    && matches!(runtime, "node" | "nodejs" | "bun"))
                .then(|| {
                    self.best_agent(|agent| {
                        agent
                            .interpreter_scripts
                            .iter()
                            .any(|pattern| pattern == segments.last().unwrap_or(&""))
                    })
                })
                .flatten()
                .map(|agent| agent.name.clone())
            })
    }

    /// An adapter's full-argv predicate. The returned index is the script token.
    fn match_argv_script(&self, argv: &[String]) -> Option<(String, usize)> {
        let agent = self.best_agent(|agent| {
            agent
                .argv_script
                .is_some_and(|matcher| matcher(argv).is_some())
        })?;
        let slot = (agent.argv_script?)(argv)?;
        Some((agent.name.clone(), slot))
    }

    /// The agent whose patterns name exactly this binary.
    fn match_binary(&self, base: &str) -> Option<String> {
        if let Some(agent) =
            self.best_agent(|agent| agent.binary_matcher.is_some_and(|matcher| matcher(base)))
        {
            return Some(agent.name.clone());
        }
        self.best_agent(|agent| agent.all().any(|pattern| pattern == base))
            .map(|agent| agent.name.clone())
    }

    /// Name the agent running in a pane, in decreasing order of how deliberate
    /// the evidence is: the command the pane was spawned with, then the OSC
    /// title the agent sets for itself, then -- for distinctive names only --
    /// its output.
    fn detect_agent(
        &self,
        title: Option<&str>,
        low_bottom: &str,
        base_command: &str,
    ) -> Option<(String, &'static str)> {
        let cmd = base_command.to_lowercase();
        let title = title.map(|t| t.to_lowercase()).unwrap_or_default();

        // Deliberate signals: somebody typed this, or the agent published it.
        for (region, source) in [(&cmd, "launch_command"), (&title, "osc_title")] {
            if let Some(a) = self.best_agent(|agent| {
                agent
                    .all()
                    .any(|pattern| contains_agent_word(region, pattern))
            }) {
                return Some((a.name.clone(), source));
            }
        }
        // Incidental signal: pane output. Only names that can't be ordinary words.
        self.best_agent(|agent| {
            if agent.name == "arc-studio" {
                // The slogan or a copied CLI command alone is incidental shell
                // output. Arc Studio's actual TUI prints both on one banner row.
                return arc_studio_banner(low_bottom);
            }
            agent
                .distinct
                .iter()
                .any(|pattern| contains_agent_word(low_bottom, pattern))
        })
        .map(|agent| (agent.name.clone(), "screen_text"))
    }
}

/// The bare binary name of an argv token: no directory, no `.exe`, and no
/// leading `-` (login shells appear as `-zsh`).
pub(crate) fn binary_name(token: &str) -> &str {
    token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .trim_start_matches('-')
        .trim_end_matches(".exe")
}

/// The basename of a script without the extension used by common interpreters.
fn strip_script_extension(token: &str) -> &str {
    token
        .strip_suffix(".cjs")
        .or_else(|| token.strip_suffix(".mjs"))
        .or_else(|| token.strip_suffix(".js"))
        .or_else(|| token.strip_suffix(".py"))
        .unwrap_or(token)
}

/// Whether a process command line is an interactive shell. A pane whose scan
/// finds only its shell root has no foreground job left.
pub(crate) fn is_shell_command(command: &str) -> bool {
    let Some(first) = Manifests::command_tokens(command).into_iter().next() else {
        return false;
    };
    matches!(
        binary_name(&first.to_lowercase()),
        "sh" | "bash"
            | "zsh"
            | "dash"
            | "ksh"
            | "mksh"
            | "fish"
            | "tcsh"
            | "csh"
            | "nu"
            | "elvish"
            | "xonsh"
            | "pwsh"
            | "powershell"
            | "cmd"
    )
}

/// Runtimes that execute an agent as a script, so the name to look for is the
/// argument rather than argv[0].
pub(crate) fn is_interpreter(base: &str) -> bool {
    matches!(
        base,
        "node"
            | "nodejs"
            | "bun"
            | "deno"
            | "npx"
            | "pnpm"
            | "yarn"
            | "python"
            | "python3"
            | "py"
            | "uv"
            | "uvx"
            | "ruby"
            | "perl"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
    )
}

/// Conservatively unwrap `env KEY=value command ...`.
///
/// Only that form is unwrapped: a leading `env` followed by zero or more
/// `KEY=value` assignments, then a command. Flags after `env` are an unknown
/// wrapper and the original argv is left untouched -- later arguments are not
/// scanned for an agent-looking path.
fn unwrap_leading_env(tokens: &[String]) -> &[String] {
    let Some(first) = tokens.first() else {
        return tokens;
    };
    if binary_name(&first.to_lowercase()) != "env" {
        return tokens;
    }
    let mut i = 1;
    while i < tokens.len() {
        let t = &tokens[i];
        if t.starts_with('-') {
            return tokens;
        }
        if !t.contains('=') {
            return &tokens[i..];
        }
        i += 1;
    }
    &tokens[i..]
}

/// Index of the script an interpreter will run, among the arguments after
/// argv[0]. Flags are skipped. Values consumed by `-r`, `--require`, and
/// `--loader` are skipped with their option. The first remaining argument is
/// the script; later arguments are not scanned.
fn interpreter_script_slot(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg.starts_with('-') {
            if matches!(arg, "-r" | "--require" | "--loader") {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        return Some(i);
    }
    None
}

/// True when `needle` appears in `hay` as a **standalone word**.
///
/// A plain substring test is not good enough here: the haystack is whatever the
/// pane happens to be showing, and short agent names hide inside ordinary words
/// — `amp` alone is a substring of *example*, *sample*, *stamped*, *champion*
/// and *implementation*, so a Claude pane printing "for example" renamed itself
/// to the amp agent. Path separators are excluded from the boundary set too, or
/// listing `~/.kiro` names the pane kiro. `-` and `_` still count as boundaries
/// so `claude-code` and `claude_code` keep matching.
fn contains_agent_word(hay: &str, needle: &str) -> bool {
    let boundary = |c: Option<char>| match c {
        None => true,
        Some(c) => !c.is_alphanumeric() && !matches!(c, '.' | '/' | '\\'),
    };
    hay.match_indices(needle).any(|(i, _)| {
        boundary(hay[..i].chars().next_back()) && boundary(hay[i + needle.len()..].chars().next())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::vt::alacritty::AlacrittyEngine;
    use crate::terminal::vt::VtEngine;

    #[test]
    fn agent_identity_strings_include_aliases_beyond_the_canonical_id() {
        let manifests = Manifests::builtin();
        for name in [
            "claude",
            "cursor-agent",
            "kilocode",
            "pi-coding-agent",
            "opencode2",
            "agy",
            "letta-code",
            "hermes-cli",
        ] {
            assert!(manifests.identifies_agent(name), "{name}");
        }
        for name in ["terraform", "zsh", "program", "cursoragent"] {
            assert!(!manifests.identifies_agent(name), "{name}");
        }
    }

    #[test]
    fn shell_commands_are_recognized_across_platform_forms() {
        for command in [
            "-zsh",
            "/bin/bash --login",
            "fish",
            r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#,
            r"C:\Windows\System32\cmd.exe",
        ] {
            assert!(is_shell_command(command), "{command}");
        }
        for command in [
            "",
            "terraform apply",
            "node /usr/lib/claude/cli.js",
            "zshrc",
        ] {
            assert!(!is_shell_command(command), "{command}");
        }
    }

    #[test]
    fn identity_resolution_never_evaluates_state_rules() {
        let manifests = Manifests::builtin();
        let before = state_rule_evaluations_for_test();
        for (title, bottom, base, known, running) in [
            (
                None,
                "do you want to proceed",
                "zsh",
                "",
                vec!["pi".to_string()],
            ),
            (Some("Claude"), "esc to interrupt", "zsh", "", vec![]),
            (None, "", "zsh", "pi", vec![]),
            (None, "Claude", "zsh", "pi", vec!["zsh".to_string()]),
        ] {
            let resolved = identity(title, bottom, base, known, &running, &manifests);
            let full = classify_with_composer(
                title, bottom, false, false, base, known, &running, &manifests, None,
            );
            assert_eq!(resolved, (full.agent, full.identity_source));
        }
        assert_eq!(state_rule_evaluations_for_test() - before, 4);
        let before = state_rule_evaluations_for_test();
        assert_eq!(
            identity(
                None,
                "do you want to proceed",
                "zsh",
                "",
                &["pi".to_string()],
                &manifests
            ),
            ("pi".to_string(), "process_tree")
        );
        assert_eq!(state_rule_evaluations_for_test(), before);
    }

    fn state(bottom: &str, activity: bool, input: bool) -> State {
        classify(
            Some("claude"),
            bottom,
            activity,
            input,
            "claude",
            "claude",
            &[],
            &Manifests::builtin(),
        )
        .state
    }

    const CLAUDE_COMMAND_APPROVAL_SCREEN: &str = r#"Bash command

  rtk ls -la
  List files in current directory with details

This command requires approval

Do you want to proceed?
  1. Yes
  2. Yes, and don’t ask again for: rtk ls *
❯ 3. No"#;

    const CLAUDE_PLAN_APPROVAL_SCREEN: &str = r#"Claude's plan

Implement the requested change and run the focused tests.

Would you like to proceed?
  1. Yes, clear context and auto-accept edits
  2. Yes, auto-accept edits
❯ 3. Yes, manually approve edits
  4. No, keep planning"#;

    fn detection_from_claude_screen(screen: &str) -> Detection {
        let manifests = Manifests::builtin();
        let rows = screen_rows("claude", &[], &manifests);
        let use_non_empty = screen_uses_non_empty_rows("claude", &[], &manifests);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(80, 30, tx, 1024 * 1024);
        let terminal_screen = screen.replace('\n', "\r\n");
        engine.advance(format!("\x1b[2J\x1b[H{terminal_screen}").as_bytes());

        assert!(
            engine.detection_text(rows).trim().is_empty(),
            "the approval card is above the ordinary bottom-row window"
        );
        let bottom = if use_non_empty {
            engine.detection_text_non_empty(rows)
        } else {
            engine.detection_text(rows)
        };
        classify(
            Some("claude"),
            &bottom,
            false,
            false,
            "claude",
            "claude",
            &[],
            &manifests,
        )
    }

    fn fx_state(bottom: &str, activity: bool, input: bool) -> State {
        classify(
            Some("fx · zai/glm-5.2"),
            bottom,
            activity,
            input,
            "zsh",
            "fx",
            &["/opt/homebrew/bin/fx".to_string()],
            &Manifests::builtin(),
        )
        .state
    }

    #[test]
    fn fx_identity_uses_process_or_title_not_incidental_output() {
        let m = Manifests::builtin();
        assert_eq!(screen_rows("", &["fx".to_string()], &m), 40);
        assert_eq!(screen_rows("claude", &["claude".to_string()], &m), 14);
        let running = classify(
            Some("zsh"),
            "generated file: effects/fx.rs",
            true,
            false,
            "zsh",
            "",
            &["/opt/homebrew/bin/fx".to_string()],
            &m,
        );
        assert_eq!(running.agent, "fx", "the running binary names the agent");

        let titled = classify(
            Some("fx · zai/glm-5.2"),
            "",
            false,
            false,
            "zsh",
            "",
            &[],
            &m,
        );
        assert_eq!(titled.agent, "fx", "fx's OSC title is deliberate evidence");

        let incidental = classify(
            Some("zsh"),
            "generated file: effects/fx.rs",
            true,
            false,
            "zsh",
            "",
            &[],
            &m,
        );
        assert_eq!(incidental.agent, "zsh", "screen prose must not name fx");
    }

    #[test]
    fn muse_identity_accepts_native_binaries_without_trusting_prose() {
        let m = Manifests::builtin();
        assert_eq!(
            m.agent_in_processes(&[
                "/Users/me/.local/bin/muse-bin-0.2.1-R1215.1 --provider meta".into()
            ]),
            Some("muse".into())
        );
        assert_eq!(
            m.agent_in_processes(&["/Users/me/.local/bin/muse --provider echo".into()]),
            Some("muse".into())
        );
        assert_eq!(
            m.agent_in_processes(&["/usr/local/bin/muse-bin-helper".into()]),
            None,
            "a similarly named helper is not Muse Code"
        );

        let incidental = classify(
            Some("zsh"),
            "the museum uses a muse as its example",
            true,
            false,
            "zsh",
            "",
            &[],
            &m,
        );
        assert_eq!(
            incidental.agent, "zsh",
            "bare muse is never trusted from pane output"
        );
    }

    #[test]
    fn arc_studio_identity_matches_its_cli_and_scoped_node_package() {
        let manifests = Manifests::builtin();
        for command in [
            "/usr/local/bin/arc-studio",
            "node /opt/node_modules/@circle-fin/arc-studio-cli/bin/arc-studio.mjs",
            r#""C:\Program Files\nodejs\node.exe" "C:\Users\Ada Lovelace\AppData\Roaming\npm\node_modules\@circle-fin\arc-studio-cli\bin\arc-studio.mjs""#,
        ] {
            assert_eq!(
                manifests.agent_in_processes(&[command.into()]),
                Some("arc-studio".into()),
                "failed to recognize {command}"
            );
        }
        assert_eq!(
            manifests.agent_in_processes(&[
                "node /opt/node_modules/@other/arc-studio-cli/bin/cli.mjs".into()
            ]),
            None,
            "a different package must not inherit Arc Studio's identity"
        );
        assert_eq!(
            classify(
                Some("zsh"),
                "Arc Studio can deploy a contract",
                true,
                false,
                "zsh",
                "",
                &["zsh".into()],
                &manifests
            )
            .agent,
            "zsh",
            "a shell printing Arc Studio prose is still a shell"
        );
        for incidental in [
            "build onchain apps ·",
            "Run arc-studio to begin",
            "Arc Studio\nbuild onchain apps ·",
        ] {
            assert_eq!(
                classify(
                    Some("zsh"),
                    incidental,
                    false,
                    false,
                    "zsh",
                    "",
                    &[],
                    &manifests
                )
                .agent,
                "zsh",
                "incidental output must not identify Arc Studio: {incidental}"
            );
        }
        assert_eq!(
            classify(
                Some("build onchain apps ·"),
                "",
                false,
                false,
                "zsh",
                "",
                &[],
                &manifests
            )
            .agent,
            "zsh",
            "the slogan alone in an OSC title is not Arc Studio identity"
        );
        assert_eq!(
            classify(
                Some("zsh"),
                "◆ ARC STUDIO build onchain apps · v1.1.3\nnew session",
                false,
                false,
                "zsh",
                "",
                &[],
                &manifests
            )
            .agent,
            "arc-studio",
            "the TUI banner identifies the agent when process scanning is unavailable"
        );
    }

    #[test]
    fn arc_studio_tui_state_follows_work_and_question_evidence() {
        let manifests = Manifests::builtin();
        let detect = |screen: &str| {
            classify(
                Some("zsh"),
                screen,
                true,
                false,
                "zsh",
                "",
                &["node /opt/node_modules/@circle-fin/arc-studio-cli/bin/arc-studio.mjs".into()],
                &manifests,
            )
            .state
        };
        assert_eq!(detect("Arc Studio · new session"), State::Idle);
        assert_eq!(
            detect("⠹ working 12s · compile\nesc to interrupt"),
            State::Working
        );
        assert_eq!(
            detect("⠹ working 12s · compile\nesc to interrupt\n↑/↓ move · enter to submit · esc to dismiss"),
            State::Blocked
        );
        assert_eq!(
            detect(
                "You're not logged in yet. Press Enter to get the login command, or Esc to quit."
            ),
            State::Blocked
        );
    }

    #[test]
    fn arc_studio_login_above_a_tall_blank_footer_stays_blocked() {
        let manifests = Manifests::builtin();
        let running = ["/usr/local/bin/arc-studio".to_string()];
        let rows = screen_rows("arc-studio", &running, &manifests);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(100, 32, tx, 1024 * 1024);
        engine.advance(
            b"\x1b[2J\x1b[HYou're not logged in yet. Press Enter to get the login command, or Esc to quit.",
        );
        assert!(engine.detection_text(rows).trim().is_empty());
        assert!(screen_uses_non_empty_rows("arc-studio", &[], &manifests));
        assert!(screen_uses_non_empty_rows("", &running, &manifests));
        let detection = classify(
            Some("zsh"),
            &engine.detection_text_non_empty(rows),
            false,
            false,
            "zsh",
            "arc-studio",
            &running,
            &manifests,
        );
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.prompt_evidence, PromptEvidence::Blocked);
    }

    #[test]
    fn arc_studio_banner_above_blank_footer_identifies_first_frame() {
        let manifests = Manifests::builtin();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(100, 32, tx, 1024 * 1024);
        engine.advance(b"\x1b[2J\x1b[HARC STUDIO build onchain apps \xc2\xb7 v1.1.3\r\nYou're not logged in yet. Press Enter to get the login command, or Esc to quit.");
        assert!(engine.detection_text(14).trim().is_empty());

        let screen = screen_text_for_detection(&engine, 14, false, true);
        let detection = classify(
            Some("zsh"),
            &screen,
            false,
            false,
            "zsh",
            "",
            &[],
            &manifests,
        );
        assert_eq!(detection.agent, "arc-studio");
        assert_eq!(detection.identity_source, "screen_text");
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.prompt_evidence, PromptEvidence::Blocked);

        // A failed process scan can leave a stale prior identity. The live
        // banner must still replace it before prompt routing considers Ready.
        let stale_identity = classify(
            Some("zsh"),
            &screen,
            false,
            false,
            "zsh",
            "gemini",
            &[],
            &manifests,
        );
        assert_eq!(stale_identity.agent, "arc-studio");
        assert_eq!(stale_identity.state, State::Blocked);
        assert_eq!(stale_identity.prompt_evidence, PromptEvidence::Blocked);

        // The extra scan must not promote a shell printing only the slogan.
        engine.advance(b"\x1b[2J\x1b[Hbuild onchain apps \xc2\xb7");
        assert!(screen_text_for_detection(&engine, 14, false, true)
            .trim()
            .is_empty());
    }

    #[test]
    fn hermes_identity_accepts_native_and_python_launchers_without_trusting_prose() {
        let manifests = Manifests::builtin();
        for command in [
            "/Users/me/.local/bin/hermes --tui",
            r"C:\Users\me\.local\bin\hermes.exe --resume 20260830_120000_a1b2c3",
            "/usr/bin/python3 /Users/me/.local/bin/hermes --tui",
            "/usr/bin/python3 -m hermes_cli.main --tui",
        ] {
            assert_eq!(
                manifests.agent_in_processes(&[command.to_string()]),
                Some("hermes".to_string()),
                "failed to recognize {command}"
            );
        }

        let incidental = classify(
            Some("zsh"),
            "Hermes was the messenger of the gods",
            true,
            false,
            "zsh",
            "",
            &[],
            &manifests,
        );
        assert_eq!(
            incidental.agent, "zsh",
            "the ordinary proper name must not identify a shell as Hermes CLI"
        );
    }

    #[test]
    fn hermes_state_requires_visible_interaction_evidence() {
        let manifests = Manifests::builtin();
        let detect = |title: &str, screen: &str| {
            classify(
                Some(title),
                screen,
                false,
                false,
                "zsh",
                "hermes",
                &["/Users/me/.local/bin/hermes --tui".to_string()],
                &manifests,
            )
            .state
        };

        assert_eq!(detect("⏳ Hermes", ""), State::Working);
        assert_eq!(detect("⚠ Hermes", ""), State::Blocked);
        assert_eq!(
            detect("Hermes status ✓", ""),
            State::Idle,
            "an incidental marker later in the title is not state authority"
        );
        assert_eq!(
            detect("✓ Hermes", "Ctrl+C to interrupt"),
            State::Idle,
            "the current title wins over a retained interrupt hint"
        );
        assert_eq!(
            detect(
                "Hermes",
                "Dangerous command\n1. Allow once\nEnter to confirm"
            ),
            State::Blocked
        );
        assert_eq!(
            detect(
                "Hermes",
                "Hermes needs your input\nType your answer\nEnter send"
            ),
            State::Blocked
        );
        assert_eq!(
            detect("Hermes", "running tool · msg=interrupt"),
            State::Working
        );
        assert_eq!(
            detect("Hermes", "Ask repository owner\nOther (type answer)"),
            State::Blocked
        );
        assert_eq!(detect("Hermes", "🔑 API key for provider"), State::Blocked);
        assert_eq!(detect("Hermes", "Ctrl+C to interrupt"), State::Working);
        assert_eq!(
            detect("Hermes", "documentation about dangerous command approval"),
            State::Idle,
            "labels without interactive controls are ordinary output"
        );
    }

    #[test]
    fn overlap_priority_keeps_omp_ahead_of_pi_independent_of_registry_order() {
        let mut manifests = Manifests::builtin();
        manifests.agents.reverse();
        assert_eq!(
            manifests
                .detect_agent(None, "", "oh-my-pi")
                .map(|(agent, _)| agent),
            Some("omp".to_string())
        );
    }

    #[test]
    fn omp_title_states_work_without_the_optional_integration() {
        let manifests = Manifests::builtin();
        let omp_process = vec!["bun /Users/me/.bun/bin/omp".to_string()];
        let detect = |title: &str, screen: &str| {
            classify(
                Some(title),
                screen,
                false,
                false,
                "zsh",
                "",
                &omp_process,
                &manifests,
            )
        };

        let working = detect("π : sudos", "");
        assert_eq!(working.agent, "omp");
        assert_eq!(working.identity_source, "process_tree");
        assert_eq!(working.state, State::Working);
        assert_eq!(working.state_source, "manifest_rule");

        assert_eq!(detect("π ⠋ sudos", "").state, State::Working);
        assert_eq!(detect("π ! sudos", "").state, State::Blocked);
        assert_eq!(detect("π > sudos", "esc to interrupt").state, State::Idle);
        // Windows ConPTY-mangled brand observed in live inventory titles.
        assert_eq!(detect("\u{87FA} : sudos", "").state, State::Working);
        assert_eq!(detect("\u{87FA} ! sudos", "").state, State::Blocked);
        assert_eq!(
            detect("\u{87FA} > sudos", "esc to interrupt").state,
            State::Idle
        );

        let pi = classify(
            Some("π ⠙ sudos"),
            "",
            false,
            false,
            "zsh",
            "",
            &["/usr/local/bin/pi".to_string()],
            &manifests,
        );
        assert_eq!(pi.agent, "pi");
        assert_eq!(
            pi.state,
            State::Idle,
            "OMP's branded title contract must not change Pi state"
        );
    }

    #[test]
    fn cursor_agent_command_matches_only_the_install_script() {
        let m = Manifests::builtin();
        let unix = "agent --use-system-ca /Users/me/.local/share/cursor-agent/versions/2026.10.19-6bbf2c4/index.js";
        let live = "/Users/me/.local/bin/agent --use-system-ca /Users/me/.local/share/cursor-agent/versions/2026.10.19-6bbf2c4/index.js --continue";
        let windows = r#""C:\Users\Ada Lovelace\AppData\Local\cursor-agent\versions\2026.10.19-6bbf2c4\index.js""#;
        assert_eq!(
            m.agent_in_processes(&[unix.into()]),
            Some("cursor".into()),
            "the short agent command is Cursor when it execs the install script"
        );
        assert_eq!(
            m.agent_in_processes(&[live.into()]),
            Some("cursor".into()),
            "ps records the launcher's full path as argv0"
        );
        assert_eq!(
            m.launch_args_for(&[live.into()], "cursor"),
            Some(vec!["--continue".into()])
        );
        assert_eq!(
            m.agent_in_processes(&["/usr/sbin/distnoted agent".into()]),
            None,
            "a later argument named agent is not the launcher"
        );
        assert_eq!(
            m.agent_in_processes(&[
                "node --use-system-ca /Users/me/.local/share/cursor-agent/versions/2026.10.19-6bbf2c4/index.js"
                    .into()
            ]),
            Some("cursor".into()),
            "Node running the same install script is Cursor"
        );
        assert_eq!(
            m.agent_in_processes(&[
                r#"node "C:\Users\Ada Lovelace\AppData\Local\cursor-agent\versions\2026.10.19-6bbf2c4\index.js""#
                    .into()
            ]),
            Some("cursor".into())
        );
        assert_eq!(
            m.agent_in_processes(&[format!("agent.cmd --use-system-ca {windows}")]),
            Some("cursor".into())
        );
        assert_eq!(
            m.launch_args_for(&[format!("{unix} --resume chat-1")], "cursor"),
            Some(vec!["--resume".into(), "chat-1".into()]),
            "launcher flags before the script are not user arguments"
        );
        assert_eq!(m.agent_in_processes(&["agent".into()]), None);
        assert_eq!(m.agent_in_processes(&["agent --help".into()]), None);
        assert_eq!(
            m.agent_in_processes(&["agent /tmp/index.js".into()]),
            None,
            "another program named agent is not Cursor"
        );
        assert_eq!(
            m.agent_in_processes(&[
                "vim /Users/me/.local/share/cursor-agent/versions/2026.10.19-6bbf2c4/index.js"
                    .into()
            ]),
            None,
            "opening the install script must not name the pane"
        );
        assert_eq!(
            m.agent_in_processes(&[
                "agent --use-system-ca /home/cursor-agent/.local/share/cursor-agent/versions/2026.10.19/index.js"
                    .into()
            ]),
            Some("cursor".into()),
            "an earlier cursor-agent directory must not hide the install"
        );
        assert_eq!(
            m.agent_in_processes(&["node /work/cursor-agent/index.js".into()]),
            None
        );
        assert_eq!(
            m.agent_in_processes(&[
                "node /work/cursor-agent/versions/2026.10.19-6bbf2c4/readme.md".into()
            ]),
            None
        );

        let incidental = classify(
            Some("zsh"),
            "start the agent\n",
            true,
            false,
            "zsh",
            "",
            &["zsh".into()],
            &m,
        );
        assert_eq!(incidental.agent, "zsh");
    }

    #[test]
    fn cursor_identity_replace_disables_the_install_script() {
        let mut m = Manifests::builtin();
        toml::from_str::<ManifestFile>(
            r#"
            agent = "cursor"
            [identity]
            distinct = ["cursor-agent"]
            replace = true
        "#,
        )
        .unwrap()
        .apply_identity(&mut m.agents);
        assert_eq!(
            m.agent_in_processes(&[
                "agent --use-system-ca /Users/me/.local/share/cursor-agent/versions/2026.10.19-6bbf2c4/index.js"
                    .into()
            ]),
            None
        );
        assert_eq!(
            m.agent_in_processes(&["cursor-agent".into()]),
            Some("cursor".into())
        );
    }

    #[test]
    fn muse_identity_replace_disables_the_versioned_binary_matcher() {
        let mut m = Manifests::builtin();
        toml::from_str::<ManifestFile>(
            r#"
            agent = "muse"
            [identity]
            distinct = ["custom-muse"]
            replace = true
        "#,
        )
        .unwrap()
        .apply_identity(&mut m.agents);

        assert_eq!(
            m.agent_in_processes(&["muse-bin-0.2.1-R1215.1".into()]),
            None
        );
        assert_eq!(
            m.agent_in_processes(&["custom-muse".into()]),
            Some("muse".into())
        );
    }

    #[test]
    fn antigravity_identity_replace_disables_the_packaged_binary_matcher() {
        let mut m = Manifests::builtin();
        toml::from_str::<ManifestFile>(
            r#"
            agent = "antigravity"
            [identity]
            distinct = ["custom-agy"]
            replace = true
        "#,
        )
        .unwrap()
        .apply_identity(&mut m.agents);

        assert_eq!(
            m.agent_in_processes(&[
                "/opt/homebrew/Caskroom/antigravity-cli/1.5.31,6688508300099584/antigravity".into()
            ]),
            None
        );
        assert_eq!(
            m.agent_in_processes(&["custom-agy".into()]),
            Some("antigravity".into())
        );
    }

    #[test]
    fn muse_native_interactions_override_the_working_hint() {
        let classify_muse = |bottom: &str| {
            classify(
                Some("Muse Code"),
                bottom,
                true,
                false,
                "zsh",
                "muse",
                &["muse-bin-0.2.1-R1215.1".into()],
                &Manifests::builtin(),
            )
            .state
        };
        assert_eq!(
            classify_muse("Which files?\nEnter to toggle · Esc to interrupt"),
            State::Blocked
        );
        assert_eq!(
            classify_muse("Do you trust this workspace?\nTrust and continue"),
            State::Blocked
        );
        assert_eq!(
            classify_muse("◆ Working (2s · esc to interrupt)"),
            State::Working
        );
    }

    #[test]
    fn fx_native_activity_rows_report_working() {
        assert_eq!(fx_state("• Thinking (5s)", false, false), State::Working);
        assert_eq!(
            fx_state(
                "Provider unavailable · HTTP 503 · retrying request in 4s · attempt 4/10",
                false,
                false,
            ),
            State::Working
        );
        assert_eq!(
            fx_state("running | 1 command started", false, false),
            State::Working
        );
        assert_eq!(
            fx_state("• (12s) (↑169 ↓5.1k)", false, false),
            State::Working
        );
        assert_eq!(
            fx_state("streamed response\n  (↑1.5k ↓20)", true, false),
            State::Working
        );
    }

    #[test]
    fn fx_idle_prompt_ignores_terminal_probe_activity() {
        assert_eq!(
            fx_state("𝒇x\n┃\nauto · zai/glm-5.2", true, false),
            State::Idle,
            "PTY capability traffic alone must not make an idle fx pane Working"
        );
        assert_eq!(
            fx_state(
                "last response (↑10 ↓20)\n┃\nauto · zai/glm-5.2",
                true,
                false
            ),
            State::Idle,
            "a retained token counter above the input rail is still idle"
        );
    }

    #[test]
    fn fx_native_interactions_report_blocked() {
        assert_eq!(
            fx_state(
                "• Thinking (4s)\nPermission needed · Choose one\nEnter Confirm    Esc Cancel",
                true,
                false,
            ),
            State::Blocked,
            "approval must outrank a lingering activity row"
        );
        assert_eq!(
            fx_state(
                "Should we proceed?\n1) Yes\n2) No\nEnter Answer · Esc Cancel",
                false,
                false,
            ),
            State::Blocked,
            "question prompts wait for the user"
        );
        assert_eq!(
            fx_state(
                "Subagent worker needs permission\nEnter Confirm    Esc Cancel",
                false,
                false,
            ),
            State::Blocked
        );
    }

    #[test]
    fn launch_args_extracted_after_the_agent_token() {
        let m = Manifests::builtin();
        // Direct binary at an absolute path; original case is preserved.
        assert_eq!(
            m.launch_args_for(
                &[
                    "/opt/homebrew/bin/claude --model Opus --permission-mode bypassPermissions"
                        .into()
                ],
                "claude",
            ),
            Some(vec![
                "--model".into(),
                "Opus".into(),
                "--permission-mode".into(),
                "bypassPermissions".into(),
            ])
        );
        // Interpreter form: the tail starts after the script slot that names the
        // agent, and the interpreter's own args before it are ignored.
        assert_eq!(
            m.launch_args_for(
                &["python /usr/local/bin/aider --model gpt-4o --yes".into()],
                "aider"
            ),
            Some(vec!["--model".into(), "gpt-4o".into(), "--yes".into()])
        );
        // A plain shell, and a different agent, both yield nothing for claude.
        assert!(m.launch_args_for(&["zsh -l".into()], "claude").is_none());
        assert!(m
            .launch_args_for(&["codex --model o".into()], "claude")
            .is_none());
        // An agent launched with no flags yields an empty tail (Some, not None).
        assert_eq!(
            m.launch_args_for(&["claude".into()], "claude"),
            Some(vec![])
        );
        // Empty quoted arguments are real argv entries and must survive so a
        // relaunch does not silently change the agent's configuration.
        assert_eq!(
            m.launch_args_for(&[r#"claude --model "" --yes"#.into()], "claude"),
            Some(vec!["--model".into(), "".into(), "--yes".into()])
        );
        // Windows escapes a quote with an odd run of backslashes inside a
        // quoted argument; the escaped quote must remain part of the value.
        assert_eq!(
            m.launch_args_for(
                &["claude --append-system-prompt \"say \\\"hi\\\"\"".into()],
                "claude",
            ),
            Some(vec!["--append-system-prompt".into(), "say \"hi\"".into()])
        );
        // An even run before a closing quote becomes half as many backslashes,
        // and the quote remains the delimiter.
        assert_eq!(
            m.launch_args_for(&["claude --cwd \"C:\\work\\\\\"".into()], "claude"),
            Some(vec!["--cwd".into(), r#"C:\work\"#.into()])
        );
        // Windows process inspection supplies the full Node command line, so
        // Pi's npm package name in the script slot resolves to the agent.
        assert_eq!(
            m.agent_in_processes(&[
                r#""C:\Program Files\nodejs\node.exe" C:\Users\me\AppData\Roaming\npm\node_modules\@earendil-works\pi-coding-agent\dist\cli.js"#.into()
            ]),
            Some("pi".into())
        );
        // An ambiguous brand name is still deliberate when it is the script
        // basename in a running interpreter command.
        assert_eq!(
            m.agent_in_processes(&[r#"node C:\tools\grok.js"#.into()]),
            Some("grok".into())
        );
        // A bare agent name in an unrelated project directory is not an
        // installed package and must not identify the pane.
        assert_eq!(
            m.agent_in_processes(&[r#"node C:\work\claude\build.js"#.into()]),
            None
        );
        // Package-directory matching remains available for npm shim paths.
        assert_eq!(
            m.agent_in_processes(&[r#"node C:\work\node_modules\claude\build.js"#.into()]),
            Some("claude".into())
        );
        // Scoped npm packages use the package name after the `@scope` segment.
        assert_eq!(
            m.agent_in_processes(&[
                r#"node C:\work\node_modules\@earendil-works\pi-coding-agent\dist\cli.js"#.into()
            ]),
            Some("pi".into())
        );
        let antigravity_unix = "/Users/me/.local/bin/agy --conversation ec33ebf9-0cba-4100-8142-c61503f6c587 --sandbox";
        assert_eq!(
            m.agent_in_processes(&[antigravity_unix.into()]),
            Some("antigravity".into())
        );
        assert_eq!(
            m.launch_args_for(&[antigravity_unix.into()], "antigravity"),
            Some(vec![
                "--conversation".into(),
                "ec33ebf9-0cba-4100-8142-c61503f6c587".into(),
                "--sandbox".into(),
            ])
        );
        let antigravity_windows = r#"C:\Users\me\AppData\Local\agy\bin\agy.exe -p "fix the tests""#;
        assert_eq!(
            m.agent_in_processes(&[antigravity_windows.into()]),
            Some("antigravity".into())
        );
        assert_eq!(
            m.launch_args_for(&[antigravity_windows.into()], "antigravity"),
            Some(vec!["-p".into(), "fix the tests".into()])
        );
        let antigravity_cask = "/opt/homebrew/Caskroom/antigravity-cli/1.5.31,6688508300099584/antigravity --conversation ec33ebf9-0cba-4100-8142-c61503f6c587 --sandbox";
        assert_eq!(
            m.agent_in_processes(&[antigravity_cask.into()]),
            Some("antigravity".into())
        );
        assert_eq!(
            m.launch_args_for(&[antigravity_cask.into()], "antigravity"),
            Some(vec![
                "--conversation".into(),
                "ec33ebf9-0cba-4100-8142-c61503f6c587".into(),
                "--sandbox".into(),
            ])
        );
        let antigravity_cask_env = "env AGY_CLI_DISABLE_AUTO_UPDATE=true /usr/local/Caskroom/antigravity-cli/1.5.31/antigravity --model gemini-4";
        assert_eq!(
            m.agent_in_processes(&[antigravity_cask_env.into()]),
            Some("antigravity".into())
        );
        assert_eq!(
            m.launch_args_for(&[antigravity_cask_env.into()], "antigravity"),
            Some(vec!["--model".into(), "gemini-4".into()])
        );
        assert_eq!(
            m.agent_in_processes(&[
                r#"C:\Users\me\AppData\Local\antigravity-cli\bin\antigravity.exe -c"#.into()
            ]),
            Some("antigravity".into())
        );
        assert_eq!(
            m.agent_in_processes(&["/opt/antigravity-cli/antigravity".into()]),
            Some("antigravity".into())
        );
        for non_cli in [
            "/Applications/Antigravity.app/Contents/MacOS/Antigravity",
            r"C:\Users\me\AppData\Local\Programs\Antigravity\Antigravity.exe",
            "/usr/local/bin/antigravity",
            "/opt/homebrew/Caskroom/antigravity-cli/.metadata/antigravity",
            "/Users/me/antigravity-cli/target/debug/antigravity",
            "/opt/homebrew/Caskroom/antigravity-cli/1.5.31/helper",
        ] {
            assert_eq!(
                m.agent_in_processes(&[non_cli.into()]),
                None,
                "{non_cli} must not be claimed as Antigravity CLI"
            );
        }

        let kilo_unix = "/opt/homebrew/bin/kilo --session ses_123 --model anthropic/claude";
        assert_eq!(
            m.agent_in_processes(&[kilo_unix.into()]),
            Some("kilo".into())
        );
        assert_eq!(
            m.launch_args_for(&[kilo_unix.into()], "kilo"),
            Some(vec![
                "--session".into(),
                "ses_123".into(),
                "--model".into(),
                "anthropic/claude".into(),
            ])
        );
        assert_eq!(
            m.agent_in_processes(&[r#"C:\Users\me\bin\kilocode.exe --continue"#.into()]),
            Some("kilo".into())
        );
        assert_eq!(
            m.agent_in_processes(&[
                r#"node C:\Users\me\AppData\Roaming\npm\node_modules\@kilocode\cli\bin\kilo --prompt "review""#.into()
            ]),
            Some("kilo".into()),
            "the exact scoped npm package identifies Kilo on Windows"
        );
    }

    #[test]
    fn kilo_uses_process_identity_and_generic_state_rules() {
        let manifests = Manifests::builtin();
        let running = ["/usr/local/bin/kilo".to_string()];
        let detect = |screen: &str| {
            classify(
                Some("zsh"),
                screen,
                false,
                false,
                "zsh",
                "",
                &running,
                &manifests,
            )
        };

        let blocked = detect("Run this command? [y/n]");
        assert_eq!(blocked.agent, "kilo");
        assert_eq!(blocked.identity_source, "process_tree");
        assert_eq!(blocked.state, State::Blocked);
        assert_eq!(
            detect("⠹ Thinking… (esc to interrupt)").state,
            State::Working
        );
        assert_eq!(detect("Ready").state, State::Idle);

        let incidental = classify(
            Some("zsh"),
            "this archive weighs one kilo",
            false,
            false,
            "zsh",
            "",
            &[],
            &manifests,
        );
        assert_eq!(
            incidental.agent, "zsh",
            "the ordinary word kilo is never trusted from terminal prose"
        );
    }

    #[test]
    fn scoped_pi_packages_distinguish_omp_from_pi() {
        let m = Manifests::builtin();
        let omp_bun = "/Users/me/.bun/bin/bun /Users/me/.bun/install/global/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js --model anthropic/claude";
        assert_eq!(
            m.agent_in_processes(&[omp_bun.into()]),
            Some("omp".into()),
            "OMP's scoped package must not degrade to Pi"
        );
        assert_eq!(
            m.launch_args_for(&[omp_bun.into()], "omp"),
            Some(vec!["--model".into(), "anthropic/claude".into()])
        );
        assert!(m.launch_args_for(&[omp_bun.into()], "pi").is_none());

        let omp_windows = r#""C:\Program Files\nodejs\node.exe" C:\Users\me\AppData\Roaming\npm\node_modules\@oh-my-pi\pi-coding-agent\dist\cli.js --yes"#;
        assert_eq!(
            m.agent_in_processes(&[omp_windows.into()]),
            Some("omp".into())
        );

        let pi_node = "/usr/local/bin/node /Users/me/.nvm/lib/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js --provider openai";
        assert_eq!(m.agent_in_processes(&[pi_node.into()]), Some("pi".into()));

        let detection = classify(
            Some("zsh"),
            "",
            false,
            false,
            "zsh",
            "",
            &[omp_bun.into()],
            &m,
        );
        assert_eq!(detection.agent, "omp");
        assert_eq!(detection.identity_source, "process_tree");

        let omp_named_script = "/Users/me/.bun/install/global/node_modules/@oh-my-pi/pi-coding-agent/bin/pi-coding-agent";
        assert_eq!(
            m.agent_in_processes(&[format!("node {omp_named_script}")]),
            Some("omp".into()),
            "the scoped package must win over Pi's shared script basename"
        );
        let pi_named_script =
            "/Users/me/.nvm/lib/node_modules/@earendil-works/pi-coding-agent/bin/pi-coding-agent";
        assert_eq!(
            m.agent_in_processes(&[format!("node {pi_named_script}")]),
            Some("pi".into())
        );
    }

    #[test]
    fn interpreter_script_slot_skips_require_value() {
        let m = Manifests::builtin();
        let cmd = r#"node --require C:\hooks\loader.js C:\Users\me\AppData\Roaming\npm\node_modules\@earendil-works\pi-coding-agent\dist\cli.js --yes"#;
        assert_eq!(m.agent_in_processes(&[cmd.into()]), Some("pi".into()));
        assert_eq!(
            m.launch_args_for(&[cmd.into()], "pi"),
            Some(vec!["--yes".into()])
        );
    }

    #[test]
    fn interpreter_script_slot_skips_loader_value() {
        let m = Manifests::builtin();
        let cmd = r#"node --loader C:\hooks\loader.js C:\Users\me\AppData\Roaming\npm\node_modules\@earendil-works\pi-coding-agent\dist\cli.js --yes"#;
        assert_eq!(m.agent_in_processes(&[cmd.into()]), Some("pi".into()));
        assert_eq!(
            m.launch_args_for(&[cmd.into()], "pi"),
            Some(vec!["--yes".into()])
        );
    }

    #[test]
    fn interpreter_script_slot_ignores_agent_looking_loader() {
        let m = Manifests::builtin();
        assert_eq!(
            m.agent_in_processes(&[
                r#"node --require C:\work\node_modules\pi-coding-agent\hooks\loader.js C:\work\build.js"#.into()
            ]),
            None
        );
    }

    #[test]
    fn interpreter_script_slot_unwraps_env_key_value() {
        let m = Manifests::builtin();
        let cmd = r#"env FOO=bar node C:\work\node_modules\@earendil-works\pi-coding-agent\dist\cli.js --yes"#;
        assert_eq!(m.agent_in_processes(&[cmd.into()]), Some("pi".into()));
        assert_eq!(
            m.launch_args_for(&[cmd.into()], "pi"),
            Some(vec!["--yes".into()])
        );
    }

    #[test]
    fn newer_claude_token_counter_reads_working() {
        // Recent Claude Code shows "✢ Inferring… (12s · ↓ 3.2k tokens)" with no
        // "esc to interrupt" and a non-braille spinner, so only the streaming
        // token counter proves it is working.
        assert_eq!(
            state("✢ Inferring… (12s · ↓ 3.2k tokens)", false, false),
            State::Working
        );
        // The done line is past-tense with no counter and must stay idle, even
        // though it starts with the same ✻ glyph.
        assert_eq!(state("✻ Cogitated for 18s", false, false), State::Idle);
        assert_eq!(state("✻ Worked for 47s", false, false), State::Idle);
    }

    #[test]
    fn tall_interaction_panels_use_non_empty_screen_rows() {
        let manifests = Manifests::builtin();
        assert!(screen_uses_non_empty_rows("claude", &[], &manifests));
        assert!(screen_uses_non_empty_rows(
            "",
            &["/usr/local/bin/claude".to_string()],
            &manifests
        ));
        assert!(screen_uses_non_empty_rows(
            "codex",
            &["/usr/local/bin/codex".to_string()],
            &manifests
        ));
    }

    #[test]
    fn claude_command_approval_screen_is_blocked() {
        let detection = detection_from_claude_screen(CLAUDE_COMMAND_APPROVAL_SCREEN);
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.prompt_evidence, PromptEvidence::Blocked);
        assert_eq!(detection.state_source, "manifest_rule");
        assert_eq!(detection.rule_priority, Some(300));
    }

    #[test]
    fn codex_sign_in_above_blank_footer_blocks_prompt_submission() {
        let manifests = Manifests::builtin();
        let screen = "Welcome to Codex, OpenAI's command-line coding agent\n\n\
            Sign in with ChatGPT to use Codex as part of your paid plan\n\
            or connect an API key for usage-based billing\n\n\
            > 1. Sign in with ChatGPT\n\
            2. Sign in with Device Code\n\
            3. Provide your own API key\n\n\
            Press enter to continue";
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(120, 32, tx, 1024 * 1024);
        engine.advance(format!("\x1b[2J\x1b[H{}", screen.replace('\n', "\r\n")).as_bytes());

        assert!(
            engine.detection_text(14).trim().is_empty(),
            "the normal bottom-row window misses the first-run chooser"
        );
        let bottom = engine.detection_text_non_empty(14);
        let detection = classify(
            Some("Codex"),
            &bottom,
            false,
            false,
            "codex",
            "codex",
            &["/usr/local/bin/codex".to_string()],
            &manifests,
        );
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.prompt_evidence, PromptEvidence::Blocked);
        assert_eq!(
            prompt_evidence(Some("Codex"), &bottom, "codex", &manifests),
            PromptEvidence::Blocked
        );
    }

    #[test]
    fn codex_prompt_marker_text_alone_is_not_positive_prompt_evidence() {
        let manifests = Manifests::builtin();
        let bottom = "Ready to review.\n\n  › Write tests\n  100% context left";
        let detection = classify(
            Some("Codex"),
            bottom,
            false,
            false,
            "codex",
            "codex",
            &["/usr/local/bin/codex".to_string()],
            &manifests,
        );
        assert_eq!(detection.state, State::Idle);
        assert_eq!(detection.prompt_evidence, PromptEvidence::Unknown);
        assert_eq!(
            prompt_evidence(Some("Codex"), bottom, "codex", &manifests),
            PromptEvidence::Unknown
        );
    }

    /// The idle prompt from issue #461: a diff of a page whose UI says
    /// "Enter to select · Esc to cancel" is still on screen above it.
    const CLAUDE_IDLE_BELOW_MENU_WORDS: &str = "⏺ Update(players.html)\n  12 +  <p class=\"hint\">Enter to select · Esc to cancel</p>\n  40 +    // enter to confirm, esc to cancel\n✻ Worked for 11s · done 7:27 AM\n────────────────────────────────────────────────────────────────────────────────\n❯ \n────────────────────────────────────────────────────────────────────────────────\n  Opus 5.5 | high\n  563.3K | ~/fleet\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ⧉ players · ← for agents";

    fn claude_detection(bottom: &str, title: &str, live_composer: Option<bool>) -> Detection {
        classify_with_composer(
            Some(title),
            bottom,
            false,
            false,
            "claude",
            "claude",
            &["/usr/local/bin/claude".to_string()],
            &Manifests::builtin(),
            live_composer,
        )
    }

    #[test]
    fn menu_words_in_claude_transcript_do_not_block_its_live_prompt() {
        // "esc to cancel" is also a generic working hint, so the transcript
        // must be left out entirely, not only skipped for blocked rules.
        let live = claude_detection(CLAUDE_IDLE_BELOW_MENU_WORDS, "✳ Claude Code", Some(true));
        assert_eq!(live.state, State::Idle);
        assert_eq!(live.prompt_evidence, PromptEvidence::Unknown);
        assert_eq!(
            prompt_evidence_with_composer(
                Some("✳ Claude Code"),
                CLAUDE_IDLE_BELOW_MENU_WORDS,
                "claude",
                &Manifests::builtin(),
                Some(true),
            ),
            PromptEvidence::Unknown,
            "queued input is not held for a menu that is not there"
        );

        // Without a live input box the same words are still read as a menu,
        // exactly as before; the probe is what tells the two apart.
        let unproven = claude_detection(CLAUDE_IDLE_BELOW_MENU_WORDS, "✳ Claude Code", None);
        assert_eq!(unproven.state, State::Blocked);
        assert_eq!(unproven.rule_priority, Some(320));
    }

    #[test]
    fn claude_still_reads_working_from_its_status_line_above_the_prompt() {
        let prompt = "────────────────────────────────────────\n❯ \n────────────────────────────────────────\n  ⏵⏵ accept edits on (shift+tab to cycle)";
        let transcript =
            "⏺ Bash(echo 'Enter to select · Esc to cancel')\n  ⎿  Enter to select · Esc to cancel";
        for status in [
            "⠹ Thinking… (esc to interrupt)",        // braille spinner builds
            "✢ Inferring… (12s · ↓ 3.2k tokens)",    // current builds: token counter
            "✳ Cogitating… (4s · esc to interrupt)", // older builds: interrupt hint
            "◐ Thinking… (3s)",                      // half-circle spinner builds
        ] {
            let screen =
                format!("{transcript}\n{status}\n  ⎿  Tip: press ? for shortcuts\n{prompt}");
            let detection = claude_detection(&screen, "✳ Claude Code", Some(true));
            assert_eq!(detection.state, State::Working, "{status}");
        }
        // The same screen after the turn: the done line is not a working hint.
        let done = format!("{transcript}\n✻ Worked for 11s · done 7:27 AM\n{prompt}");
        assert_eq!(
            claude_detection(&done, "✳ Claude Code", Some(true)).state,
            State::Idle
        );
        // No status line at all: only the input box and the rows below it.
        let bare = format!("{transcript}\n{prompt}");
        assert_eq!(
            claude_detection(&bare, "✳ Claude Code", Some(true)).state,
            State::Idle
        );
    }

    /// The reporter's second screen in #461: an earlier message relays another
    /// agent's prompt footer while Claude is thinking. That is working, not a
    /// menu.
    #[test]
    fn a_relayed_prompt_footer_does_not_block_a_thinking_claude() {
        let screen = "> Worker 3 is waiting: Enter to confirm · Esc to cancel\n\
            ⏺ I'll look at worker 3's screen.\n\
            ✶ Pondering… (6s · ↓ 1.1k tokens)\n\
            ────────────────────────────────────────\n\
            ❯ \n\
            ────────────────────────────────────────\n  \
            ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents";
        let detection = claude_detection(screen, "✳ Claude Code", Some(true));
        assert_eq!(detection.state, State::Working);
        assert_eq!(
            claude_detection(screen, "✳ Claude Code", None).state,
            State::Blocked
        );
    }

    /// A conversation line that only starts with a status glyph is not the
    /// live status line (#465 review): `* Esc to cancel` must not read as a
    /// working hint when Claude shows no status line.
    #[test]
    fn a_glyph_led_conversation_line_is_not_claude_status() {
        let prompt = "────────────────────────────────────────\n❯ \n────────────────────────────────────────\n  ⏵⏵ accept edits on (shift+tab to cycle)";
        for old in [
            "* Esc to cancel",
            "· Esc to cancel",
            "✻ esc to cancel",
            "* Worked on esc to cancel",
        ] {
            let screen = format!("{old}\n{prompt}");
            let detection = claude_detection(&screen, "✳ Claude Code", Some(true));
            assert_eq!(detection.state, State::Idle, "{old}");
            // Even a real-looking status line is ignored when conversation
            // (a column-0 entry) sits between it and the input box.
            let screen = format!("✢ Inferring… (esc to interrupt)\n⏺ Done.\n{prompt}");
            assert_eq!(
                claude_detection(&screen, "✳ Claude Code", Some(true)).state,
                State::Idle
            );
        }
        for status in [
            "✻ Worked for 11s · done 7:27 AM",
            "✻ Cooked for 6s · done 12:25 PM",
            "✢ Inferring… (12s · ↓ 3.2k tokens)",
            "· Pondering… (6s · esc to interrupt)",
            "⠹ Thinking… (esc to interrupt)",
            "  ✢ Inferring… (2s)",
            "◐ Thinking… (3s)",
        ] {
            assert!(is_claude_status_line(status), "{status}");
        }
    }

    #[test]
    fn a_blocked_title_still_blocks_claude_with_a_live_prompt() {
        let detection =
            claude_detection(CLAUDE_IDLE_BELOW_MENU_WORDS, "Action required", Some(true));
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.rule_region, Some("title"));
    }

    #[test]
    fn only_claude_skips_transcript_menu_words() {
        let bottom = "Enter to select · Esc to cancel";
        let detection = classify_with_composer(
            Some("Codex"),
            bottom,
            false,
            false,
            "codex",
            "codex",
            &["/usr/local/bin/codex".to_string()],
            &Manifests::builtin(),
            Some(true),
        );
        assert_eq!(detection.state, State::Blocked);
    }

    /// The probe that vouches for the prompt: Claude's idle screen with its
    /// cursor in the input box is a live composer, while its real menus, which
    /// replace the input box, are not.
    #[test]
    fn claude_menus_are_never_a_live_composer() {
        let probe = |screen: &str, cursor: Option<(usize, usize)>| {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut engine = AlacrittyEngine::new(80, 30, tx, 1024 * 1024);
            let screen = screen.replace('\n', "\r\n");
            engine.advance(format!("\x1b[2J\x1b[H{screen}").as_bytes());
            if let Some((row, col)) = cursor {
                engine.advance(format!("\x1b[{row};{col}H").as_bytes());
            }
            engine.claude_composer_evidence()
        };
        use crate::terminal::vt::ClaudeComposerEvidence;
        // Row 6 (1-based) is the `❯` prompt line of the idle screen.
        assert_eq!(
            probe(CLAUDE_IDLE_BELOW_MENU_WORDS, Some((6, 3))),
            ClaudeComposerEvidence::Ready
        );
        for menu in [CLAUDE_COMMAND_APPROVAL_SCREEN, CLAUDE_PLAN_APPROVAL_SCREEN] {
            assert_eq!(probe(menu, None), ClaudeComposerEvidence::Absent);
        }
    }

    #[test]
    fn claude_theme_picker_is_unknown_without_a_live_composer() {
        let manifests = Manifests::builtin();
        let bottom = "Let's get started.\nChoose the text style that looks best with your terminal\n❯ 2. Dark mode";
        let detection = classify(
            Some("Claude Code"),
            bottom,
            false,
            false,
            "claude",
            "claude",
            &["/usr/local/bin/claude".to_string()],
            &manifests,
        );
        assert!(prompt_requires_positive_evidence("claude"));
        assert_eq!(detection.prompt_evidence, PromptEvidence::Unknown);
        assert_eq!(
            prompt_evidence(Some("Claude Code"), bottom, "claude", &manifests),
            PromptEvidence::Unknown
        );
    }

    #[test]
    fn opencode_requires_live_composer_evidence() {
        let manifests = Manifests::builtin();
        let detection = classify(
            Some("OpenCode"),
            "Starting OpenCode...",
            false,
            false,
            "opencode",
            "opencode",
            &["/usr/local/bin/opencode --standalone".to_string()],
            &manifests,
        );
        assert!(prompt_requires_positive_evidence("opencode"));
        assert_eq!(detection.state, State::Idle);
        assert_eq!(detection.prompt_evidence, PromptEvidence::Unknown);
    }

    #[test]
    fn claude_plan_approval_screen_is_blocked() {
        let detection = detection_from_claude_screen(CLAUDE_PLAN_APPROVAL_SCREEN);
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.state_source, "manifest_rule");
        assert_eq!(detection.rule_priority, Some(300));
    }

    #[test]
    fn claude_approval_prose_without_controls_is_idle() {
        assert_eq!(
            state(
                "The docs say this command requires approval. Would you like to proceed later?",
                false,
                false,
            ),
            State::Idle
        );
    }

    #[test]
    fn half_circle_busy_spinner_reads_working() {
        // Some Claude Code builds animate a half-circle busy spinner (◐◑◒◓)
        // instead of braille; a line beginning with one means work.
        assert_eq!(state("◐ Thinking…", false, false), State::Working);
        assert_eq!(state("◓ Doing the thing", false, false), State::Working);
        // A star-led done line is still idle — stars are not spinner glyphs here.
        assert_eq!(state("✻ Cogitated for 18s", false, false), State::Idle);
    }

    #[test]
    fn managed_ota_manifests_load_from_the_managed_subdir() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("luvus-managed-mf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let managed = dir.join("managed");
        fs::create_dir_all(&managed).unwrap();
        // An OTA-style manifest that teaches claude a custom working marker.
        fs::write(
            managed.join("claude.toml"),
            "agent = \"claude\"\n\
             [[rule]]\n\
             state = \"working\"\n\
             priority = 250\n\
             region = \"screen\"\n\
             all = [\"zzz-marker\"]\n",
        )
        .unwrap();
        let m = Manifests::load(&dir);
        let d = classify(
            Some("claude"),
            "zzz-marker showing",
            false,
            false,
            "claude",
            "claude",
            &[],
            &m,
        );
        assert_eq!(
            d.state,
            State::Working,
            "a managed/ manifest rule took effect"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_parses_accepts_valid_and_rejects_garbage() {
        assert!(manifest_parses(
            "agent = \"claude\"\n[[rule]]\nstate = \"working\"\nregion = \"screen\"\nall = [\"x\"]\n"
        ));
        assert!(!manifest_parses("this is not toml ["));
    }

    #[test]
    fn permission_prompt_is_blocked() {
        assert_eq!(
            state("Do you want to proceed? (y/n)", true, false),
            State::Blocked
        );
        assert_eq!(
            state("Run this command? [y/n]", false, false),
            State::Blocked
        );
    }

    #[test]
    fn selection_menu_is_blocked_not_working() {
        let d = state(
            "Choose:\n1. Yes\n  Enter to select · Esc to cancel",
            true,
            false,
        );
        assert_eq!(d, State::Blocked);
    }

    #[test]
    fn spinner_is_working_even_while_typing() {
        assert_eq!(
            state("⠹ Thinking… (esc to interrupt)", true, true),
            State::Working
        );
    }

    // Regression: a line that merely *starts* with the Braille Pattern Blank
    // (U+2800) — an invisible padding cell, not whitespace, that many TUIs use to
    // indent — must not read as a running spinner. It used to pin an idle agent to
    // "working". A real (non-blank) braille frame still counts.
    #[test]
    fn braille_blank_padding_is_not_a_spinner() {
        assert_eq!(
            state("\u{2800}\u{2800}> ready for your next task", true, false),
            State::Idle,
            "a braille-blank-padded idle line is Idle, not Working"
        );
        assert_eq!(
            state("\u{280B} working on it", true, false),
            State::Working,
            "a real (non-blank) braille spinner frame still reads Working"
        );
    }

    #[test]
    fn interrupt_hint_is_working() {
        assert_eq!(
            state("· 1.2k tokens · esc to interrupt", true, false),
            State::Working
        );
    }

    #[test]
    fn typing_at_prompt_is_idle() {
        assert_eq!(state("> write me a function", true, true), State::Idle);
    }

    #[test]
    fn agent_output_without_a_marker_is_idle() {
        // A recognised agent is working only on positive evidence. Bare output
        // (no spinner, no interrupt hint) proves nothing — most visibly the
        // welcome screen a CLI prints on launch.
        assert_eq!(state("streaming plain text", true, false), State::Idle);
        assert_eq!(
            state(
                "✻ Welcome to Claude Code!\n\n  /help for help\n\n> ",
                true,
                false
            ),
            State::Idle,
            "a launching agent is idle, not working"
        );
    }

    #[test]
    fn shell_output_is_working_fallback() {
        // Plain shells keep the activity fallback (drives `wait` on commands).
        let d = classify(
            None,
            "compiling foo v0.1.0",
            true,
            false,
            "zsh",
            "",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Working);
    }

    #[test]
    fn kimi_moon_spinner_is_working() {
        // Kimi animates a moon phase for background agents; a line starting with
        // one reads as working just like a braille spinner.
        let d = classify(
            Some("kimi"),
            "🌖 running task…",
            true,
            false,
            "kimi",
            "kimi",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Working);
    }

    #[test]
    fn kimi_approval_panel_is_blocked() {
        // The approval footer outranks a lingering spinner reading.
        let d = classify(
            Some("kimi"),
            "Run this command?\n rm -rf build\n ↑/↓ select · 1/2 choose · ↵ confirm",
            true,
            false,
            "kimi",
            "kimi",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Blocked);
    }

    #[test]
    fn grok_running_a_subagent_is_working() {
        // Grok swaps its `Ctrl+c:cancel` footer for a subagent line while a
        // subagent runs; without a rule for it the pane read Idle throughout.
        let d = classify(
            Some("grok"),
            "  * Run File issue to lift config live into configlist\n  * Running 1 subagent\n\n  o 1 subagent still running - send a message to interrupt",
            true,
            false,
            "grok",
            "grok",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Working);
    }

    #[test]
    fn grok_permission_card_is_blocked() {
        // Grok's permission card shows Always/Never allow together; that pair
        // reads as Blocked even for an edit the generic prompt list wouldn't catch.
        let d = classify(
            Some("grok"),
            "Allow Edit?\n  src/main.rs\n\n  Allow    Always allow: this file    Never allow:",
            true,
            false,
            "grok",
            "grok",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Blocked);

        // The reject affordance on a bash-command card is also Blocked.
        let d = classify(
            Some("grok"),
            "Allow command?\n  cargo test\n\n  Yes    No, reject (type to add feedback)",
            true,
            false,
            "grok",
            "grok",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Blocked);
    }

    #[test]
    fn grok_busy_footer_is_working() {
        // Grok's own interrupt hint uses `Ctrl+c:cancel` punctuation.
        let d = classify(
            Some("grok"),
            "Editing files…\n  Ctrl+c:cancel",
            true,
            false,
            "grok",
            "grok",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Working);
    }

    // An agent's UI does not print its own name on every frame. Switching tabs or
    // clicking into the pane makes it repaint, and that repaint must not
    // re-classify a known agent as a plain shell.
    #[test]
    fn known_agent_stays_idle_when_its_name_is_off_screen() {
        let d = classify(
            None,                    // no OSC title
            "> \n  ? for shortcuts", // repaint: no agent name, no markers
            true,                    // the repaint produced output
            false,                   // and the user did not type
            "zsh",                   // launched through a shell
            "claude",                // but the pane is KNOWN to be claude
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(
            d.state,
            State::Idle,
            "a repaint with no marker must not read as working"
        );
    }

    #[test]
    fn quiet_is_idle() {
        let d = classify(
            None,
            "$ ",
            false,
            false,
            "zsh",
            "",
            &[],
            &Manifests::builtin(),
        );
        assert_eq!(d.state, State::Idle);
        assert_eq!(d.agent, "zsh");
    }

    #[test]
    fn user_manifest_rule_overrides_by_priority() {
        // A user rule with a higher priority flips detection for its agent.
        let toml = r#"
            agent = "claude"
            [[rule]]
            state = "blocked"
            priority = 500
            region = "screen"
            any = ["my custom prompt"]
        "#;
        let mut m = Manifests::builtin();
        m.rules
            .extend(toml::from_str::<ManifestFile>(toml).unwrap().into_rules());
        let d = classify(
            Some("claude"),
            "here is my custom prompt >",
            true,
            false,
            "claude",
            "claude",
            &[],
            &m,
        );
        assert_eq!(d.state, State::Blocked, "user rule applies");
        // The same text for a different agent is unaffected (rule is claude-only).
        let d2 = classify(
            Some("codex"),
            "here is my custom prompt >",
            true,
            false,
            "codex",
            "codex",
            &[],
            &m,
        );
        assert_eq!(d2.state, State::Idle, "user rule is scoped to its agent");
    }

    #[test]
    fn later_equal_priority_rule_overrides_managed_rule() {
        let rules = r#"
            agent = "claude"
            [[rule]]
            state = "working"
            priority = 250
            region = "screen"
            any = ["same marker"]
            [[rule]]
            state = "blocked"
            priority = 250
            region = "screen"
            any = ["same marker"]
        "#;
        let mut manifests = Manifests::builtin();
        manifests
            .rules
            .extend(toml::from_str::<ManifestFile>(rules).unwrap().into_rules());
        let detection = classify(
            Some("claude"),
            "same marker",
            true,
            false,
            "claude",
            "claude",
            &[],
            &manifests,
        );
        assert_eq!(detection.state, State::Blocked);
    }

    #[test]
    fn successful_process_scan_without_agent_is_command_fallback() {
        let detection = classify(
            Some("claude"),
            "claude welcome",
            true,
            false,
            "zsh",
            "claude",
            &["cargo test".to_string()],
            &Manifests::builtin(),
        );
        assert_eq!(detection.agent, "zsh");
        assert_eq!(detection.identity_source, "command_fallback");
    }

    #[test]
    fn successful_process_scan_replaces_a_stale_identity() {
        let detection = classify(
            Some("claude"),
            "claude prompt",
            false,
            false,
            "cmd.exe",
            "claude",
            &[
                r#"cmd.exe /d /k C:\Users\me\.grok\bin\grok.exe --prompt-file C:\Users\me\task.md"#
                    .into(),
                r#"C:\Users\me\.grok\bin\grok.exe --prompt-file C:\Users\me\task.md"#.into(),
            ],
            &Manifests::builtin(),
        );
        assert_eq!(detection.agent, "grok");
        assert_eq!(detection.identity_source, "process_tree");
    }

    /// A pane is named after the agent *running in it*, never after a word that
    /// happens to be on screen. `amp` is a substring of "example", "sample",
    /// "stamped" and "implementation", so a Claude pane printing ordinary prose
    /// renamed itself to the amp agent; listing `~/.kiro` renamed a shell to
    /// kiro. Both then propagated to the sidebar, the AGENTS list, and API clients.
    #[test]
    fn ordinary_words_do_not_name_an_agent() {
        let m = Manifests::builtin();
        // `known` empty: the pane has no established agent identity yet, which
        // is exactly when a stray word could invent one.
        let named = |title: Option<&str>, screen: &str, base: &str| {
            classify(title, screen, true, false, base, "", &[], &m).agent
        };

        for prose in [
            "for example, run the build",
            "a sample config",
            "cargo test --example foo",
            "stamped output",
            "the implementation examples",
            "champion",
        ] {
            assert_eq!(
                named(Some("zsh"), prose, "zsh"),
                "zsh",
                "ordinary prose must not name an agent: {prose:?}"
            );
        }

        // Path fragments are not agents either.
        assert_eq!(
            named(Some("zsh"), ".kiro/settings/mcp.json\n", "zsh"),
            "zsh",
            "listing ~/.kiro must not turn a shell into the kiro agent"
        );

        // Names that are also ordinary words are believed only where they were
        // placed deliberately: the spawned command or the agent's own title.
        assert_eq!(
            named(Some("zsh"), "error: cursor is out of bounds\n", "zsh"),
            "zsh",
            "a compiler error must not name the pane cursor"
        );
        assert_eq!(
            named(Some("zsh"), "warning: unused variable `droid`\n", "zsh"),
            "zsh"
        );
        assert_eq!(
            named(Some("zsh"), "you have to grok it first\n", "zsh"),
            "zsh"
        );
        // "pi" is an ordinary word (and hides in "api"/"pip"): incidental output
        // must not name it, but the spawn command and its own title do.
        assert_eq!(
            named(Some("zsh"), "pip install requests\n", "zsh"),
            "zsh",
            "the word pi in output must not name the pi agent"
        );
        assert_eq!(named(Some("zsh"), "", "pi"), "pi", "command names it");
        assert_eq!(named(Some("pi"), "", "zsh"), "pi", "title names it");
        assert_eq!(
            named(Some("zsh"), "pi-coding-agent starting\n", "zsh"),
            "pi",
            "the npm binary is distinctive enough to trust from output"
        );
        // omp: the brand + npm binary are distinctive; bare "omp" is ambiguous
        // (ordinary prose can contain it) and is trusted only from the spawn
        // command or OSC title.
        assert_eq!(named(Some("zsh"), "", "omp"), "omp", "command names it");
        assert_eq!(named(Some("omp"), "", "zsh"), "omp", "title names it");
        assert_eq!(
            named(Some("zsh"), "oh-my-pi session restored\n", "zsh"),
            "omp",
            "the brand string is distinctive enough to trust from output"
        );
        // Registry order matters: "oh-my-pi" word-contains pi's ambiguous
        // token, so omp must be consulted before pi or this pane reads as pi.
        assert_eq!(
            named(Some("zsh"), "", "oh-my-pi"),
            "omp",
            "an oh-my-pi command/title must not degrade to pi"
        );
        assert_eq!(
            named(Some("oh-my-pi"), "", "zsh"),
            "omp",
            "an oh-my-pi title must not degrade to pi"
        );
        assert_eq!(
            named(Some("zsh"), "compiles with omp flags\n", "zsh"),
            "zsh",
            "the word omp in output must not name the agent"
        );
        assert_eq!(named(Some("amp"), "", "zsh"), "amp", "title names it");
        assert_eq!(named(Some("zsh"), "", "droid"), "droid", "command names it");
        assert_eq!(
            named(Some("zsh"), "cursor-agent v1\n", "zsh"),
            "cursor",
            "the CLI binary is distinctive enough to trust from output"
        );

        // Distinctive names still resolve from output — bare and hyphenated.
        assert_eq!(named(Some("zsh"), "claude\n", "zsh"), "claude");
        assert_eq!(named(Some("zsh"), "claude-code v2\n", "zsh"), "claude");
    }

    /// Identity is configurable, not hardcoded: a manifest can tighten a
    /// built-in agent (drop the ambiguous `cursor`, keep `cursor-agent`) and can
    /// teach luvus an agent it has never heard of, so detection follows a new
    /// CLI without waiting for a release.
    #[test]
    fn user_manifest_can_refine_and_add_agent_identity() {
        let apply = |toml: &str, m: &mut Manifests| {
            toml::from_str::<ManifestFile>(toml)
                .unwrap()
                .apply_identity(&mut m.agents);
        };

        // Built-in: `cursor` is ambiguous, so the title still names it.
        let mut m = Manifests::builtin();
        let named = |m: &Manifests, title: Option<&str>, screen: &str, cmd: &str| {
            classify(title, screen, true, false, cmd, "", &[], m).agent
        };
        assert_eq!(named(&m, Some("cursor"), "", "zsh"), "cursor");

        // Tighten it: only the CLI binary counts now.
        apply(
            r#"
            agent = "cursor"
            [identity]
            distinct = ["cursor-agent"]
            replace = true
        "#,
            &mut m,
        );
        assert_eq!(
            named(&m, Some("cursor"), "", "zsh"),
            "zsh",
            "`replace` drops the built-in ambiguous pattern"
        );
        assert_eq!(named(&m, Some("cursor-agent"), "", "zsh"), "cursor");

        // Teach it an agent that does not exist in the built-in registry.
        let mut m2 = Manifests::builtin();
        assert!(!m2.is_agent("nimbus"));
        apply(
            r#"
            agent = "nimbus"
            [identity]
            distinct = ["nimbus-cli"]
            ambiguous = ["nimbus"]
        "#,
            &mut m2,
        );
        assert!(m2.is_agent("nimbus"), "the new agent is recognised");
        assert_eq!(
            named(&m2, Some("zsh"), "nimbus-cli v3 ready\n", "zsh"),
            "nimbus",
            "a distinct pattern is trusted from pane output"
        );
        assert_eq!(
            named(&m2, Some("zsh"), "the nimbus is a cloud\n", "zsh"),
            "zsh",
            "an ambiguous pattern is not trusted from pane output"
        );
    }

    /// Identity comes from the pane's processes, because an agent is a program
    /// and not a word on a screen. This is the signal that survives a pane
    /// printing prose about other agents — the failure that put "amp" and
    /// "kiro" in the sidebar for panes running neither.
    #[test]
    fn running_process_outranks_screen_text() {
        let m = Manifests::builtin();
        let named = |screen: &str, running: &[String]| {
            classify(Some("zsh"), screen, true, false, "zsh", "", running, &m).agent
        };
        let proc = |c: &str| vec![c.to_string()];

        // The screen is talking about other agents; the process is the truth.
        assert_eq!(
            named("see the claude docs\n", &proc("/opt/homebrew/bin/amp")),
            "amp",
            "a real amp process beats the word claude on screen"
        );
        assert_eq!(
            named(
                "installing opencode from npm\n",
                &proc("node /usr/local/bin/claude")
            ),
            "claude"
        );

        // A shell that merely mentions agents is still just a shell.
        assert_eq!(
            named("see the claude docs\n", &proc("-zsh")),
            "zsh",
            "no agent process means no agent, whatever the screen says"
        );
        assert_eq!(
            named("the copilot subscription page\n", &proc("-zsh")),
            "zsh"
        );
        assert_eq!(named("gemini is a constellation\n", &proc("-zsh")), "zsh");
        assert_eq!(
            named("read the Antigravity documentation\n", &proc("-zsh")),
            "zsh"
        );
        assert_eq!(
            named(
                "",
                &proc("/Applications/Antigravity.app/Contents/MacOS/Antigravity")
            ),
            "zsh",
            "the desktop editor binary is not the Antigravity CLI"
        );
        assert_eq!(
            named(
                "Requesting permission for:\nDo you want to proceed?",
                &proc("/Users/me/.local/bin/agy")
            ),
            "antigravity"
        );
        let blocked = classify(
            Some("agy"),
            "Requesting permission for:\nDo you want to proceed?",
            true,
            false,
            "zsh",
            "",
            &proc("/Users/me/.local/bin/agy"),
            &m,
        );
        assert_eq!(blocked.state, State::Blocked);
        let working = classify(
            Some("agy"),
            "⠹ Working on the task",
            true,
            false,
            "zsh",
            "",
            &proc("C:\\Users\\me\\AppData\\Local\\agy\\bin\\agy.exe"),
            &m,
        );
        assert_eq!(working.state, State::Working);

        // Flags never count as the binary, and .exe is stripped.
        assert_eq!(named("", &proc("cargo test --example amp")), "zsh");
        assert_eq!(named("", &proc("C:\\tools\\droid.exe")), "droid");

        // No scan available (Windows / remote / `ps` failed) → text heuristics,
        // which must keep working rather than reporting "no agents at all".
        assert_eq!(named("claude\n", &[]), "claude");
    }

    #[test]
    fn opencode_v2_preview_name_normalizes_to_the_canonical_agent() {
        let manifests = Manifests::builtin();

        assert_eq!(
            manifests.agent_in_processes(&["/Users/me/.opencode/bin/opencode2 --auto".into()]),
            Some("opencode".into())
        );
        assert_eq!(
            manifests.agent_in_processes(&[
                r#"C:\Users\me\.opencode\bin\opencode2.exe --session ses_123"#.into()
            ]),
            Some("opencode".into())
        );
        assert_eq!(
            manifests.agent_in_processes(&["/usr/local/bin/opencode --session ses_v1".into()]),
            Some("opencode".into())
        );
        assert_eq!(
            manifests.launch_args_for(
                &["/Users/me/.opencode/bin/opencode2 --session ses_2".into()],
                "opencode"
            ),
            Some(vec!["--session".into(), "ses_2".into()])
        );

        let prose = classify(
            Some("zsh"),
            "OpenCode 2 is available in beta\n",
            true,
            false,
            "zsh",
            "",
            &["-zsh".into()],
            &manifests,
        );
        assert_eq!(prose.agent, "zsh");
    }

    #[test]
    fn letta_identity_uses_the_binary_or_exact_scoped_package() {
        let manifests = Manifests::builtin();
        for command in [
            "/usr/local/bin/letta --conversation conversation-123",
            "node /usr/local/lib/node_modules/@letta-ai/letta-code/letta.js --new",
            "npx @letta-ai/letta-code --resume",
            r#""C:\Program Files\nodejs\node.exe" "C:\Users\me\AppData\Roaming\npm\node_modules\@letta-ai\letta-code\letta.js" --resume"#,
            "bun /home/me/.bun/install/global/node_modules/@letta-ai/letta-code/letta.js",
        ] {
            assert_eq!(
                manifests.agent_in_processes(&[command.to_string()]),
                Some("letta".to_string()),
                "failed to recognize {command}"
            );
        }

        let prose = classify(
            Some("zsh"),
            "Read the Letta documentation before continuing\n",
            true,
            false,
            "zsh",
            "",
            &["-zsh".into()],
            &manifests,
        );
        assert_eq!(prose.agent, "zsh");
    }

    #[test]
    fn letta_state_uses_its_documented_terminal_title_contract() {
        let manifests = Manifests::builtin();
        let detect = |title: &str| {
            classify(
                Some(title),
                "",
                false,
                false,
                "letta",
                "letta",
                &["/usr/local/bin/letta".to_string()],
                &manifests,
            )
            .state
        };

        assert_eq!(detect("⠹ Memo"), State::Working);
        assert_eq!(detect("[ ! ] Action Required | Memo"), State::Blocked);
        assert_eq!(detect("Memo"), State::Idle);
    }

    #[test]
    fn devin_identity_needs_deliberate_evidence() {
        let manifests = Manifests::builtin();
        for command in [
            "/usr/local/bin/devin",
            r"C:\Users\me\AppData\Local\devin\cli\bin\devin.exe --resume quiet-meadow",
            // Windows delivers the PEB command line quoted, which is how
            // an install path containing spaces stays one argv token.
            "\"C:\\Users\\Ada Lovelace\\AppData\\Local\\devin\\cli\\bin\\devin.exe\"",
        ] {
            assert_eq!(
                manifests.agent_in_processes(&[command.to_string()]),
                Some("devin".to_string()),
                "failed to recognize {command}"
            );
        }

        // The bare launch command names the agent when no process scan is
        // available (Windows, remote)...
        let launched = classify(
            Some("zsh"),
            "",
            false,
            false,
            "devin",
            "devin",
            &[],
            &manifests,
        );
        assert_eq!(launched.agent, "devin");
        assert_eq!(launched.identity_source, "launch_command");

        // ...but `devin` is also a person's name, so prose must not claim it.
        let prose = classify(
            Some("zsh"),
            "Devin reviewed our pull request yesterday\n",
            true,
            false,
            "zsh",
            "",
            &[],
            &manifests,
        );
        assert_eq!(prose.agent, "zsh");
    }

    #[test]
    fn devin_state_reads_its_trust_and_interrupt_screens() {
        let manifests = Manifests::builtin();
        let detect = |screen: &str| {
            classify(
                Some("zsh"),
                screen,
                false,
                false,
                "zsh",
                "devin",
                &["/usr/local/bin/devin".to_string()],
                &manifests,
            )
            .state
        };

        // Both wordings of the workspace-trust menu.
        assert_eq!(
            detect("Do you trust the authors of this directory?\n❭ 1 Yes, trust\n· 2 No, exit\n"),
            State::Blocked
        );
        assert_eq!(
            detect("Do you trust the authors of luvus?\n❭ 1 Yes, trust\n· 2 No, exit\n"),
            State::Blocked
        );
        // Its interrupt hint is not a generic WORKING_HINT.
        assert_eq!(detect("Thinking… esc again to interrupt\n"), State::Working);
        assert_eq!(
            detect("Running tests · esc twice to interrupt\n"),
            State::Working
        );
        // Its permission menu already matches the generic prompt list.
        assert_eq!(
            detect("Run cargo test?\n❭ 1 Yes, allow once\n· 2 Yes, allow for this session\n"),
            State::Blocked
        );
        assert_eq!(
            detect("❭ Ask Devin to build features, fix bugs, or work on your code\n"),
            State::Idle
        );
    }

    // The live trust screen, transcribed from a captured pane: the CLI paints
    // it on the first five rows of the grid and leaves everything below blank,
    // so the ordinary bottom-row window sees only empty rows.
    const DEVIN_WORKSPACE_TRUST_SCREEN: &str = r#"PS C:\luvus-devin-demo> devin
Do you trust the authors of this directory?
For security, devin.exe should not be run in directories with untrusted content.
· 1 Yes, trust C:\luvus-devin-demo
❭ 2 No, exit"#;

    #[test]
    fn devin_trust_screen_sits_above_the_bottom_rows() {
        let manifests = Manifests::builtin();
        let running = ["/usr/local/bin/devin".to_string()];
        let rows = screen_rows("devin", &running, &manifests);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(80, 30, tx, 1024 * 1024);
        let screen = DEVIN_WORKSPACE_TRUST_SCREEN.replace('\n', "\r\n");
        engine.advance(format!("\x1b[2J\x1b[H{screen}").as_bytes());

        assert!(
            engine.detection_text(rows).trim().is_empty(),
            "the trust menu is above the ordinary bottom-row window"
        );
        assert!(screen_uses_non_empty_rows("devin", &running, &manifests));
        let detection = classify(
            Some("devin"),
            &engine.detection_text_non_empty(rows),
            false,
            false,
            "devin",
            "devin",
            &running,
            &manifests,
        );
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.state_source, "manifest_rule");
    }

    const CODEX_FOLDER_TRUST_SCREEN: &str = r#"
  Folder access
  /home/user/project

  Trust this folder? Codex can read, edit, and run files here, subject to your
  permission settings. Folder settings can run code automatically, even
  without a model request. Continue only if you trust these files. Your trust
  decision will be saved.

› 1. Trust and continue
  2. Back to Agent Command Center

  enter continue · esc back"#;

    #[test]
    fn codex_folder_trust_screen_is_blocked() {
        let manifests = Manifests::builtin();
        let running = ["/usr/local/bin/codex".to_string()];
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(80, 24, tx, 1024 * 1024);
        let screen = CODEX_FOLDER_TRUST_SCREEN.replace('\n', "\r\n");
        engine.advance(format!("\x1b[2J\x1b[H{screen}").as_bytes());
        let detect = |bottom: &str| {
            classify(
                Some("codex"),
                bottom,
                false,
                false,
                "codex",
                "codex",
                &running,
                &manifests,
            )
        };

        let bottom = engine.detection_text_non_empty(screen_rows("codex", &running, &manifests));
        let detection = detect(&bottom);
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.prompt_evidence, PromptEvidence::Blocked);
        assert_eq!(detection.rule_priority, Some(310));
        assert_eq!(
            detect(
                "Trust this folder? Codex can read, edit, and run files here … \
                 › 1. Trust and continue  2. Quit · enter continue · esc quit"
            )
            .state,
            State::Blocked
        );
        assert_eq!(
            detect(
                "• The prompt asks \"Trust this folder?\", offers \"Trust and continue\", \
                 and ends with \"enter continue · esc quit\".\n\n\
                 › Summarize recent commits\n\n  100% context left"
            )
            .state,
            State::Idle
        );
    }

    // The first launch in an untrusted folder, from issue #477. Antigravity
    // paints this menu on the first rows and leaves a blank footer under it,
    // with the model status on the last row.
    const ANTIGRAVITY_WORKSPACE_TRUST_SCREEN: &str = r#"Accessing workspace:
/tmp/example-project
Do you trust the contents of this project?
Antigravity CLI requires permission to read, edit, and execute files here.
> Yes, I trust this folder
  No, exit
  ↑/↓ Navigate · enter Confirm"#;

    fn antigravity_detection(bottom: &str, running: &[String]) -> Detection {
        classify(
            Some("agy"),
            bottom,
            true,
            false,
            "agy",
            "antigravity",
            running,
            &Manifests::builtin(),
        )
    }

    #[test]
    fn antigravity_workspace_trust_screen_is_blocked() {
        let running = ["/usr/bin/agy --model gemini-3.8-flash-low -i Reply ok.".to_string()];
        let trust = antigravity_detection(ANTIGRAVITY_WORKSPACE_TRUST_SCREEN, &running);
        assert_eq!(trust.agent, "antigravity");
        assert_eq!(trust.state, State::Blocked);
        assert_eq!(trust.state_source, "manifest_rule");
        assert_eq!(trust.prompt_evidence, PromptEvidence::Blocked);
        assert_eq!(trust.rule_priority, Some(310));
        assert_eq!(trust.rule_region, Some("screen"));

        // The model status can sit on its own last row. The menu is still blocked.
        let with_status = antigravity_detection(
            &format!("{ANTIGRAVITY_WORKSPACE_TRUST_SCREEN}\nGemini 3.5 Flash (High)"),
            &running,
        );
        assert_eq!(with_status.state, State::Blocked);
        assert_eq!(with_status.prompt_evidence, PromptEvidence::Blocked);
        // Moving the cursor to the exit row leaves the same menu on screen.
        assert_eq!(
            antigravity_detection(
                "Do you trust the contents of this project?\n  Yes, I trust this folder\n> No, exit\n  ↑/↓ Navigate · enter Confirm",
                &running,
            )
            .state,
            State::Blocked
        );

        // A trusted folder's composer and an in-progress turn keep their readings.
        let idle = antigravity_detection(
            "────────────────────────────────\n>\n────────────────────────────────\n? for shortcuts",
            &running,
        );
        assert_eq!(idle.state, State::Idle);
        assert_eq!(idle.state_source, "no_positive_state_evidence");
        assert_eq!(
            antigravity_detection("⣾ Working...\nesc to cancel", &running).state,
            State::Working
        );
        // Quoting the question, or the menu without its confirm hint, is not
        // the live trust screen.
        assert_eq!(
            antigravity_detection(
                "The CLI asked \"Do you trust the contents of this project?\" before the turn.\n>\n? for shortcuts",
                &running,
            )
            .state,
            State::Idle
        );
        assert_eq!(
            antigravity_detection(
                "Do you trust the contents of this project?\n> Yes, I trust this folder\n>\n? for shortcuts",
                &running,
            )
            .state,
            State::Idle
        );
        // The full menu can remain above the composer after it is dismissed.
        // The live rows are the composer, so this is idle.
        let inactive = antigravity_detection(
            "Do you trust the contents of this project?\n\
             Antigravity CLI requires permission to read, edit, and execute files here.\n\
             > Yes, I trust this folder\n\
               No, exit\n\
               ↑/↓ Navigate · enter Confirm\n\
             ────────────────────────────────\n\
             >\n\
             ────────────────────────────────\n\
             ? for shortcuts",
            &running,
        );
        assert_eq!(inactive.state, State::Idle);
        assert_eq!(inactive.state_source, "no_positive_state_evidence");
        assert_eq!(inactive.prompt_evidence, PromptEvidence::Unknown);
    }

    #[test]
    fn antigravity_trust_screen_sits_above_the_bottom_rows() {
        let manifests = Manifests::builtin();
        let running = ["/usr/bin/agy".to_string()];
        assert!(screen_uses_non_empty_rows("", &running, &manifests));
        assert!(screen_uses_non_empty_rows("antigravity", &[], &manifests));
        assert!(screen_uses_non_empty_rows(
            "",
            &[r"C:\Users\me\AppData\Local\agy\bin\agy.exe".to_string()],
            &manifests
        ));

        let rows = screen_rows("antigravity", &running, &manifests);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(80, 30, tx, 1024 * 1024);
        let screen = ANTIGRAVITY_WORKSPACE_TRUST_SCREEN.replace('\n', "\r\n");
        engine
            .advance(format!("\x1b[2J\x1b[H{screen}\x1b[30;1HGemini 3.5 Flash (High)").as_bytes());

        let bottom = engine.detection_text(rows);
        assert!(
            !bottom.to_lowercase().contains("yes, i trust this folder"),
            "the trust menu is above the ordinary bottom-row window"
        );
        assert_eq!(antigravity_detection(&bottom, &running).state, State::Idle);

        let visible = engine.detection_text_non_empty(rows);
        let detection = antigravity_detection(&visible, &running);
        assert_eq!(detection.state, State::Blocked);
        assert_eq!(detection.state_source, "manifest_rule");
        assert_eq!(detection.prompt_evidence, PromptEvidence::Blocked);

        // A bottom-aligned working footer and a trusted composer stay put when
        // the same non-empty window is used.
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut working = AlacrittyEngine::new(80, 30, tx, 1024 * 1024);
        working.advance("\x1b[2J\x1b[28;1H⠹ Working...\r\nesc to cancel".as_bytes());
        assert_eq!(
            antigravity_detection(&working.detection_text_non_empty(rows), &running).state,
            State::Working
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut idle = AlacrittyEngine::new(80, 30, tx, 1024 * 1024);
        idle.advance(b"\x1b[2J\x1b[28;1H>\r\n? for shortcuts");
        let idle_detection = antigravity_detection(&idle.detection_text_non_empty(rows), &running);
        assert_eq!(idle_detection.state, State::Idle);
        assert_eq!(idle_detection.state_source, "no_positive_state_evidence");
    }
}
