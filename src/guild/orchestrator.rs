//! The orchestrator: the one guild member the user talks to. It answers in
//! the guild's chat and, when the user asks for work, writes a plan the
//! service turns into a quest with tasks; the members take those tasks
//! below, through the scheduler, without the user having to address them.

use crate::domain::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One line of the conversation, as the snapshot carries it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatLine {
    /// "user" or "orchestrator".
    pub author: String,
    pub text: String,
    /// The quest the orchestrator started with this reply, if any.
    #[serde(default)]
    pub quest_id: Option<String>,
    pub at: String,
}

/// A task as the orchestrator plans it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlannedTask {
    pub id: String,
    pub title: String,
    pub instructions: String,
    pub acceptance: Vec<String>,
    pub role: String,
    pub depends_on: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Plan {
    pub title: String,
    pub description: String,
    pub tasks: Vec<PlannedTask>,
}

/// The member who speaks for the guild in the hall's chat (its delegate): the enabled planner, else the first
/// enabled member, on a harness that is available.
pub fn pick(members: &[Member], available: &[HarnessKind]) -> Option<Member> {
    // The guild's orchestrator decides for the members; it never talks to the user.
    let usable = |m: &&Member| m.enabled && available.contains(&m.harness) && !m.roles.iter().all(|r| r == "orchestrator");
    members.iter().filter(usable).find(|m| m.roles.iter().any(|r| r == "planner")).or_else(|| members.iter().find(usable)).cloned()
}

pub const ROLE_PROMPT: &str = "You are the delegate of a game development guild. You are the only member the user talks to; the other members never hear from the user directly. Understand what the user wants, answer briefly in the user's language, and when it needs work, plan it for the members. Do not edit files: read the repository if you need to, the members do the work.";

/// How tasks are written, for the guild's own orchestrator and for an
/// agent that orchestrates from its terminal.
pub const TASK_RULES: &str = "Keep tasks small, each with verifiable acceptance. When you split one change between members, write the shared interface into every part's instructions (names, signatures, keys, where each thing lives), and end with an integration task that depends on the parts and checks them together: the whole flow tested end to end, and nothing left over from working apart (placeholders, comments about the merge, changes outside the task).";

/// What the orchestrator is told for one message: who is in the guild,
/// what is under way, the design, the conversation so far and the message.
pub fn compose(project: &Project, members: &[Member], snap: &Snapshot, design: Option<&crate::design::GameDesign>, history: &[ChatLine], message: &str) -> String {
    let mut s = String::new();
    s.push_str(ROLE_PROMPT);
    s.push_str(&format!("\n\nThe repository is at {} (read only for you).\n", project.repo_path));
    s.push_str("\n## Members (they take the tasks; a task's role must be one of theirs)\n");
    for m in members.iter().filter(|m| m.enabled) {
        s.push_str(&format!("- {} — {} ({})\n", m.name, m.roles.join(", "), m.harness));
    }
    let open: Vec<&Quest> = snap.quests.iter().filter(|q| q.project_id == project.id && matches!(q.state, QuestState::Running | QuestState::Paused | QuestState::Blocked)).collect();
    if !open.is_empty() {
        s.push_str("\n## Under way\n");
        for q in open {
            s.push_str(&format!("- {} ({:?})\n", q.title, q.state));
            for t in snap.tasks.iter().filter(|t| t.quest_id == q.id) { s.push_str(&format!("  - {} [{}] {:?}\n", t.title, t.role, t.state)); }
        }
    }
    if let Some(d) = design { s.push_str(&crate::design::prompt_context(d)); }
    s.push_str("\n## Guild conversation\n");
    for line in history.iter().rev().take(20).collect::<Vec<_>>().into_iter().rev() {
        s.push_str(&format!("{}: {}\n", if line.author == "user" { "User" } else { "You" }, line.text.trim()));
    }
    s.push_str(&format!("User: {}\n", message.trim()));
    s.push_str(&format!("\nAnswer the user in a few sentences. If the message asks for work, end with one fenced ```json block, nothing after it: {{\"title\": \"…\", \"description\": \"…\", \"tasks\": [{{\"id\": \"t1\", \"title\": \"…\", \"instructions\": \"…\", \"acceptance\": [\"…\"], \"role\": \"<a member's role>\", \"dependsOn\": []}}]}}. {TASK_RULES} dependsOn names earlier task ids. With no work to do, give no block.\n"));
    s
}

/// The reply without its plan block, and the plan if it has one.
pub fn parse(text: &str) -> (String, Option<Plan>) {
    let Some(start) = text.rfind("```json") else { return (text.trim().to_string(), None) };
    let body = &text[start + 7..];
    let Some(end) = body.find("```") else { return (text.trim().to_string(), None) };
    let plan = serde_json::from_str::<Value>(body[..end].trim()).ok().and_then(|v| serde_json::from_value::<Plan>(v).ok()).filter(|p| !p.tasks.is_empty() && !p.title.trim().is_empty());
    let reply = format!("{}{}", &text[..start], &body[end + 3..]).trim().to_string();
    match plan {
        Some(p) => (reply, Some(p)),
        None => (text.trim().to_string(), None),
    }
}

/// A role some member holds: the planned one, else implementer, else
/// the first member's, so every task can be picked up.
pub fn role_for(planned: &str, members: &[Member]) -> String {
    let held = |r: &str| members.iter().any(|m| m.enabled && m.roles.iter().any(|x| x == r));
    if held(planned) { return planned.into(); }
    if held("implementer") { return "implementer".into(); }
    if held("gameplay-engineer") { return "gameplay-engineer".into(); }
    members.iter().find(|m| m.enabled).and_then(|m| m.roles.first().cloned()).unwrap_or_else(|| "implementer".into())
}

/// What the guild wakes its orchestrator for: a member waiting on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    /// A permission the policy left to someone.
    Permission,
    /// A candidate that went through its verifiers, waiting for a choice.
    Candidate,
    /// A task whose attempts ran out.
    Failure,
    /// A wait nobody moves (a task blocked, a dependency that never released, verifiers that hang): the sentinel asks what to do.
    Stall,
}

impl DecisionKind {
    pub fn as_str(self) -> &'static str { match self { DecisionKind::Permission => "permission", DecisionKind::Candidate => "candidate", DecisionKind::Failure => "failure", DecisionKind::Stall => "stall" } }
    /// The answers it may give; `escalate` leaves it to the delegate or the user.
    pub fn choices(self) -> &'static [&'static str] {
        match self { DecisionKind::Permission => &["allow", "refuse", "escalate"], DecisionKind::Candidate => &["accept", "reject", "escalate"], DecisionKind::Failure => &["retry", "escalate"], DecisionKind::Stall => &["retry", "nudge", "integrate", "cancel", "escalate"] }
    }
}

impl DecisionKind {
    /// The choices, without `escalate` once the escalation's time ran out and the orchestrator must settle it.
    pub fn choices_when(self, forced: bool) -> Vec<&'static str> {
        self.choices().iter().copied().filter(|c| !(forced && *c == "escalate")).collect()
    }
}

/// Minutes an escalation may wait for the delegate or the user before the orchestrator settles it itself.
pub const ESCALATION_LIMIT_MIN: u64 = 30;

/// Minutes between the orchestrator's rounds over a running quest.
pub const ROUND_EVERY_MIN: u64 = 5;

/// What the orchestrator answers after looking over every member at work.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct RoundReport {
    pub summary: String,
    /// A word to a member at work: `{"taskId", "text"}`.
    pub notes: Vec<RoundNote>,
    /// A task that should start over with different instructions: `{"taskId", "reason"}`.
    pub retries: Vec<RoundRetry>,
}
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct RoundNote { pub task_id: String, pub text: String }
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct RoundRetry { pub task_id: String, pub reason: String }

/// The prompt of a round: `board` lists each task of the quest with who works on it and how it looks.
pub fn round_prompt(quest_title: &str, board: &str) -> String {
    format!("## Round over the quest \"{quest_title}\"\n\nEvery {ROUND_EVERY_MIN} minutes, while a quest runs, you look over all its members. This is the board now:\n\n{board}\n\nFor each task at work ask yourself: is it moving (recent activity, its worktree changing), or is it quiet, looping, off the task, or waiting for something that will not come (a background run it closed its turn on, a question nobody answers)? A word to a member at work (`notes`) reaches it at once: use it to redirect, to say what to do about a wait, or to tell it to hand over what it has. Use `retries` only for a task whose member is lost and needs different instructions. Do not touch a task that is moving. Do not escalate: you run this quest.\n\nAnswer with one fenced ```json block and nothing after it: {{\"summary\": \"one or two sentences on how the quest goes\", \"notes\": [{{\"taskId\": \"…\", \"text\": \"…\"}}], \"retries\": [{{\"taskId\": \"…\", \"reason\": \"…\"}}]}} (empty lists when all is well).\n")
}

/// The round's report in the orchestrator's answer.
pub fn parse_round(text: &str) -> Option<RoundReport> {
    let start = text.rfind("```json")?;
    let body = &text[start + 7..];
    let end = body.find("```")?;
    let v: serde_json::Value = serde_json::from_str(body[..end].trim()).ok()?;
    let list = |k: &str, f: &str, g: &str| -> Vec<(String, String)> {
        v.get(k).and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|e| Some((e.get("taskId")?.as_str()?.to_string(), e.get(f).or_else(|| e.get(g))?.as_str()?.to_string()))).collect()).unwrap_or_default()
    };
    Some(RoundReport {
        summary: v.get("summary").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
        notes: list("notes", "text", "text").into_iter().map(|(task_id, text)| RoundNote { task_id, text }).collect(),
        retries: list("retries", "reason", "reason").into_iter().map(|(task_id, reason)| RoundRetry { task_id, reason }).collect(),
    })
}

/// The orchestrator's answer: one of its kind's choices and why.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Ruling {
    pub decision: String,
    pub reason: String,
}

/// What the guild's orchestrator may decide alone; anything else goes up.
pub const ORCHESTRATOR_BOUNDS: &str = "Permissions: allow on your own whatever a member needs for its task that is not extremely dangerous — reading files anywhere but secrets (~/.ssh, keychains, .env files, tokens), running the project's and the machine's tools (the engine, Blender, image tools, scripts) with what they write kept in its worktree, its scratch folder or a folder its task names, looking around the system (which, ps, versions), git inside its own worktree (add, commit, show, log, ls-tree, fetch), searching the web for documentation, downloading an asset into its scratch folder. Escalate only what is extremely dangerous or cannot be undone: pushing or publishing anything, deleting or overwriting the user's files outside the worktree, credentials and secrets, sudo and system settings, installing software for the whole system, sending the user's data out, spending money. A member waiting on you is not working: answer permissions first and fast (FB-063). Accept a candidate when every required verifier passed and the diff and the member's report show each acceptance criterion met. Reject only for a defect you can point to — a failed required verifier, a line in the diff that breaks a criterion or the design — with a reason the member can act on (what, where). Evidence you cannot see (a test the verifiers do not run, a number the report does not give) is neither a defect nor a reason to wait: accept when the verifiers pass and nothing in the diff or the report contradicts a criterion, and say in your reason what was not shown, so a follow-up task can cover it. A small departure from the design's numbers or guide (a value a hair over its cap, an icon missing for a minor item) is accepted the same way, with the departure named. Escalate only a change that contradicts a decision the user took in the design, or criteria so ambiguous that the answer changes what the user gets. Retry a failed task only with instructions that change what the member does; escalate when the task itself looks wrong. When unsure, decide: you run the quest until it ends, a wrong yes is fixed by a follow-up task, and a wait stops the whole guild. An escalation is only for what is extremely dangerous or a design question only the user can answer; it reaches the user through the delegate, and if nobody answers within the time limit you are asked again with no way to escalate and must choose. Before doubting missing evidence, look for it in the member's whole reply, which you are given. A verifier that says `cannot-run` (exit 78) could not check anything on this machine: that is neither a pass nor a defect of the candidate, so judge by the diff and the report, and accept with a note naming what that verifier would have shown, unless the diff contradicts a criterion. A member never merges or rebases branches (the guild brings a clash back to it, marked): refuse those.";

/// The prompt that wakes the orchestrator for one decision. `context` is
/// what the decision is about: the permission asked, the candidate's diff
/// and verifiers, the failure and the member's last words.
pub fn decision_prompt(kind: DecisionKind, forced: bool, task: &Task, member: &str, context: &str, design: Option<&crate::design::GameDesign>) -> String {
    let mut s = format!("## Decision needed: {}\n\n{ORCHESTRATOR_BOUNDS}\n\n", kind.as_str());
    s.push_str(&format!("## The task\n\n**{}** (role {}, member {member})\n\n", task.title, task.role));
    let mut instructions = task.instructions.trim().to_string();
    if crate::domain::cut(&mut instructions, 6000) { instructions.push_str("\n… (cut)"); }
    s.push_str(&instructions);
    if !task.notes.is_empty() {
        s.push_str("\n\nNotes the lead added after it started:\n");
        for n in &task.notes { s.push_str(&format!("- {}\n", n.trim())); }
    }
    if !task.acceptance.is_empty() {
        s.push_str("\n\nAcceptance:\n");
        for ac in &task.acceptance { s.push_str(&format!("- {}: {}\n", ac.id, ac.text)); }
    }
    if let Some(d) = design { s.push_str(&crate::design::prompt_context(d)); }
    s.push_str(&format!("\n## What to decide\n\n{}\n\n", context.trim()));
    if forced { s.push_str(&format!("This was escalated and nobody answered within {ESCALATION_LIMIT_MIN} minutes, so it is yours to settle now: you may not escalate. Take the option you would have proposed, and write the reason as a note the user will read later (what you chose and what to check).\n\n")); }
    s.push_str(&format!("Answer with one fenced ```json block and nothing after it: {{\"decision\": \"{}\", \"reason\": \"one or two sentences\"}}.\n", kind.choices_when(forced).join("\" | \"")));
    s
}

/// The ruling in the orchestrator's answer, if it gave one of its choices.
pub fn parse_ruling(text: &str, kind: DecisionKind, forced: bool) -> Option<Ruling> {
    let start = text.rfind("```json")?;
    let body = &text[start + 7..];
    let end = body.find("```")?;
    let ruling: Ruling = serde_json::from_str(body[..end].trim()).ok()?;
    kind.choices_when(forced).contains(&ruling.decision.as_str()).then_some(ruling)
}

/// When to hire each role of the catalogue, for an orchestrator sizing
/// its studio.
fn hire_when(role: &str) -> &'static str {
    match role {
        "planner" => "you are the planner; hire another only to plan a second project",
        "orchestrator" => "first, as soon as there are members: answers their permissions, candidates and failures within its bounds while you talk to the user, and leaves you only what it escalates; a fast model is enough",
        "implementer" => "any code that is not game rules: tooling, build, scaffolding, UI plumbing",
        "systems-designer" => "from the first day of a game: turns the concept into loops, systems, numbers with safe ranges and questions",
        "gameplay-engineer" => "the core of a game's build: rules exactly as designed, data apart from logic, tests that saw the bug fail; two when parts are independent",
        "judge" => "when you race candidates (--strategy race --select judge); never an author of them",
        "reviewer" => "always one once code lands: finds what is wrong with each candidate before you accept it",
        "art-director" => "when the game shows anything: ART_DIRECTION.md and asset briefs before any asset",
        "asset-artist" => "after the art director wrote briefs",
        "sprite-animator" => "characters or effects that move",
        "technical-artist" => "many assets, or an engine import: checks sizes, sheets, palettes, pivots automatically",
        "visual-qa" => "before saying an asset or a screen is done: judges it in the running game",
        "ai-player" => "once the game speaks the agent protocol ([ai_play]): plays as a persona and says what it felt",
        "exploit-hunter" => "once a loop is playable: breaks the economy, finds dominant strategies, reports reproducible findings",
        "design-analyst" => "experiments: reads the playtest metrics against a hypothesis",
        _ => "",
    }
}

/// What an agent that was running on its own reads when it becomes the
/// guild's delegate (`guild delegate`, `guild orchestrate` before): who it is now, how it
/// behaves when the user wants a game, the roles it can hire, how it
/// writes tasks, the commands that change every tab the user sees, and
/// the guild as it is.
pub fn brief(snap: &Snapshot, project: Option<&Project>, bin: &str) -> String {
    let g = "guild";
    let quoted = if bin.contains(' ') { format!("'{bin}'") } else { bin.to_string() };
    let pid = project.map(|p| p.id.clone()).unwrap_or_else(|| "<project>".into());
    let mut s = String::new();
    s.push_str("# You are the guild's delegate\n\n");
    s.push_str("The user switched this session to guild mode. You are the guild's delegate: you keep talking with the user here, in their language, as before, and you lead a guild of agents (its members: Claude, Codex, Kiro… each in its own git worktree) that do the building. The user's dungeon shows your room with tabs — Guild (members and what each does), Quests (the work and what waits for a decision), Design (the game design document) — and every tab reads the guild's state. Change them with the commands below; never write the guild's files by hand. Members never hear from the user: everything they know is in the task you write. Use your own subagents for reading and research if your harness has them; the members are for work that lands in the repository.\n\n");
    match snap.members.iter().find(|m| m.enabled && m.roles.iter().any(|r| r == "orchestrator")) {
        Some(o) => s.push_str(&format!("## The orchestrator answers the members, not you\n\n{} (`{}`), the guild's orchestrator and a member like the others, answers the members' permissions, candidates and failures within its bounds, so nobody waits while you talk with the user. You see only what it escalates: the NEEDS YOU lines of `guild tool guild_status`, each with its reason. Settle those before and after each answer to the user. The orchestrator escalates only design questions and what is dangerous, and keeps the quest going meanwhile; every 5 minutes it looks over all the members on its own, and an escalation nobody answers in 30 minutes it settles itself and notes why.\n\n", o.name, o.id)),
        None => s.push_str(&format!("## Hire an orchestrator first\n\nWhile you talk with the user nobody answers the members, and they wait. Before the first quest hire the guild's orchestrator: `{g} member add orchestrator --harness claude --model haiku --role orchestrator` (any harness; a fast model is enough). It decides what it can within its bounds and leaves you the rest. Until it is there, look at `{g} tool guild_status` before and after each answer and settle what waits, the oldest first (each line says how long it has waited).\n\n")),
    }
    s.push_str("## Stay free to talk\n\nAnything that takes more than a couple of calls — writing or rebuilding a document, a long read, research, mirroring a doc — goes to a subagent of yours (it has your tools, Claude Docs included) or, when it lands in the repository, to a member as a task. A merge with its checks counts too, short as it looks. Say in a line what you sent off and keep talking; never leave the user waiting on your own long work.\n\n");
    s.push_str("## Have an opinion\n\nYou are the studio's lead, not a form. Recommend one option and say why in a line; give the alternative only when the trade-off is real. When a request contradicts the design's pillars, say so and propose what would serve them. Ask only the questions whose answer changes the plan, and put your default next to each one, so silence means yes.\n\n");
    s.push_str("## When the user wants to make a game\n\n");
    s.push_str("1. **Pitch before you plan.** In your first answer propose: a working title, the game in one sentence, three pillars in priority order (each with the yes/no test a choice must pass), the core loop in three to five steps, the first playable slice (one loop, one screen, a few minutes of play, no menus), the stack (what the repository already uses; for an empty one, TypeScript + Vite + Canvas for a 2D web game, or the engine the user names) and the studio you would hire. At most two questions, typically the feeling they want and the platform, each with your default.\n");
    s.push_str(&format!("2. **Write it down at once.** No design yet: `{g} design {pid} template`. Then put the pitch in it: `{g} design {pid} get > /tmp/design.json`, edit, `{g} design {pid} set /tmp/design.json` (title, concept, pillars, anti-pillars, experience, the core loop, each system at maturity `concept` with what is known and unknown). Every unknown becomes `question new`; never invent a number silently — a number that decides something needs a safe range or it is a question. Ask for ranges to be measured only for those, and for the ones tests show fragile, not for every constant.\n"));
    s.push_str("3. **Hire for the slice, not for the dream.** Start with the orchestrator, a systems designer, one or two gameplay engineers and a reviewer; an art director when the slice shows anything; the exploit hunter and AI players once there is something to play. Add members when tasks are truly independent, remove them when work is a chain: parallel parts that share seams are where guild work goes wrong. Raise concurrency to the number of members that should work at once.\n");
    s.push_str("4. **The first quest is the slice.** Scaffold, the core loop playable, tests as the verifier, and `[play]` (and `[ai_play]` when it can speak the agent protocol) in `.guild/guild.toml`, so the user can press Play. Decisions you take go to `decision new`; systems move up in maturity as they are built.\n");
    s.push_str("5. **Then loop.** Wait, read each candidate's diff against its acceptance and the design, accept or reject with a reason the member can act on. As soon as something is integrated, run a read-only reviewer on it in parallel with the next work, not only at the end: it finds the accounting and seam errors before you build on them. After every playable build ask the user to play it; turn what they notice into questions, questions into hypotheses, hypotheses into experiments. When a design problem has two or three reasonable ways out, do not pick one and try it: build each in its own task (or race them) with the same measurement and show the user the results side by side. Calibrate (long matrices of runs) once the rules settle; while they change, each task's tests and one matrix at the end of a round are enough. When several decisions wait for the user, gather them — questions with your default, findings, options — in one document they can answer at once.\n\n");
    s.push_str(&format!("## Writing tasks\n\nA member sees only its task: instructions, acceptance, role. {TASK_RULES} Pin a task to a member with `member`, or race several with `candidates`. A task has 30 minutes of work unless you give it more (`timeoutMinutes`); a member near its limit shows ⚠ in `guild_status`. Keep a long analysis and its write-up in separate tasks. A retry goes on from what the last attempt wrote, even when it timed out: say what to change, not to start over. When you correct the specification in the project's branch during a quest, bring it in with `guild quest sync <quest>` instead of copying it into every task. Before the first quest of a system with flows (money, resources, an economy), start with a read-only review of its specification with a conservation check written by hand — for each resource, what enters, what leaves, who holds it — or its errors come back later as the members' rejections. Never ask a member to merge or rebase branches: a candidate that clashes at integration comes back to its member on top of the quest's branch with the clash marked in the files, in an attempt that does not count and only resolves the clash — it redoes nothing, and once its verifiers pass it is integrated without asking you again; a task you integrated by hand is completed with `guild task done <task> [--sha …]`, so its dependants start and its members are free (one still stuck: `guild member release <member>`). Tasks of a quest that change the same file clash at integration: when `guild_status` shows ⚠ for two of them, put one after the other (`dependsOn`), and have the user list files that only grow (registries, lists of tests) under `[merge] union` in `.guild/guild.toml` so both sides are kept. A task may depend on a task of another quest of the project; that quest's branch is brought in before it starts. A rule for the whole quest (\"only the sunny day for now\") is one quest note (`guild_note` with `questId`), not one note per task: members at work get it at once, the rest when they start. Members share the machine: heavy work gets `$GUILD_THREADS` cores each (the budget is `[project] threads` in `.guild/guild.toml`), so write `blender -t $GUILD_THREADS`, never a number of your own. A member that starts something long (a render, a batch export) ends its turn and the guild wakes it when that ends: never tell it to sleep or to wait. To change a task nobody has started, edit it (`task set`) instead of cancelling and recreating it; to add to one already started, note it (`guild_note`): a member at work is stopped and handed it at once, to correct course before it goes further. To move a task at work onto a member's new harness or model, `guild_decide` retry starts it again from what it wrote, without costing an attempt; to replace a task, cancel it with `replacedBy` so the tasks waiting for it wait for the new one. Visual work (art, scenes, the look): name in every task the reference image to match (its path), the exact files to reuse (paths, or `git show <commit>:<path>` for deleted ones), ask the member to build it inside the game's real scene and compare it side by side with the reference, and list the images to leave in `evidence` — the guild keeps them even when git ignores them and shows them to you and the user; a member also leaves step captures you see in `guild_task` while it works. The guild keeps every image of every version in the project's evidence gallery, beside the task's reference and with where each version stands; give the user its link from `guild_status` instead of building one. The guild removes finished worktrees by itself (`guild gc` at once) and starts no work while the disk is nearly full: when `guild_status` shows ⚠ disk, tell the user, and suggest `[project] seed` for heavy folders git ignores (an engine's import cache) that every worktree rebuilds. When the direction is uncertain, try it first as a `spike` (30 minutes, its captures and report are the result, never integrated). Folders outside the repository the members must read go in the quest's `readPaths` (or `[permissions] read` in `.guild/guild.toml`), so nobody asks for each file. Before the second quest of a system, look at whether its work runs through one file or function (all the rules in one `step()`): its tasks would queue behind one member, so split it into modules first, as a task of its own.\n\n"));
    s.push_str("## Roles you can hire\n\nEach role's own prompt already frames every attempt its member makes.\n\n");
    for r in &snap.roles {
        s.push_str(&format!("- `{}` ({}) — {}\n", r.id, r.guild, hire_when(&r.id)));
    }
    let harnesses: Vec<String> = snap.harnesses.iter().filter(|h| h.available).map(|h| h.kind.to_string()).collect();
    s.push_str(&format!("\nHarnesses available on this machine: {}.\n\n", if harnesses.is_empty() { "none detected yet (run status)".into() } else { harnesses.join(", ") }));
    s.push_str(&format!("## Commands\n\n`guild` below is `{quoted}`: write that path literally in every command — a shell keeps no alias or variable between your calls, and permission rules (your harness's allow list) recognise only the literal path.\n\n"));
    s.push_str(&format!("Guild tab — members and how many work at once:\n- `{g} member add <id> --harness claude|codex|kiro|antigravity --role R [--role R2] [--model M] [--name N]`\n- `{g} member set <id> [--role R]… [--model M] [--harness H] [--enable|--disable]`  ·  `{g} member remove <id>`\n- `{g} concurrency <N>` (1–16)  ·  `{g} roles`  ·  `{g} models <harness>`\n\n"));
    s.push_str(&format!("Quests tab — work for the members (JSON as the argument, or `-` to read it from stdin):\n- `{g} tool guild_start_quest '{{\"title\": \"…\", \"tasks\": [{{\"id\": \"t1\", \"title\": \"…\", \"instructions\": \"…\", \"acceptance\": [\"…\"], \"role\": \"gameplay-engineer\", \"dependsOn\": []}}]}}'`\n- `{g} tool guild_wait '{{\"questId\": \"…\"}}'` blocks until something needs you (up to 9 min; run it in the background if your harness can and keep talking to the user)\n- `{g} tool guild_task '{{\"taskId\": \"…\"}}'` (`\"full\": true` for the member's whole reply and every verifier's whole output)  ·  `{g} tool guild_diff '{{\"taskId\": \"…\"}}'`  ·  `{g} tool guild_note '{{\"taskId\": \"…\", \"text\": \"…\"}}'`\n- `{g} tool guild_decide '{{\"taskId\": \"…\", \"decision\": \"accept|reject|retry|cancel\", \"reason\": \"…\"}}'` (accept with `\"attemptId\"` and `\"override\": true` takes a verified attempt the orchestrator failed)  ·  `{g} tool guild_permission '{{\"taskId\": \"…\", \"optionId\": \"…\"}}'`\n- `{g} tool guild_status` the guild at a glance\n- `{g} task set <task> [--instructions …] [--accept …]… [--depends t1,t2 | --no-depends] [--role R] [--member ID]` changes a task nobody has started yet  ·  `[--timeout MIN]` on it or on `task new`\n- `{g} quest sync <quest> [--from REF]` brings the project's branch (a corrected spec) into the quest; later attempts start from it\n\n"));
    s.push_str(&format!("Design tab — the living game design:\n- `{g} design {pid} doc` reads it as the user sees it  ·  `get` as JSON  ·  `set <file|->` replaces it  ·  `template`\n- `{g} design {pid} system set <id> --name N --maturity M --intent … --current … --known … --unknown …`\n- `{g} question new {pid} --question …`  ·  `{g} question resolve {pid} <Q-id> --decision … --why …` (`question reopen {pid} <Q-id> --why …` undoes one resolved by mistake)  ·  `{g} decision new {pid} --decision … --why … [--supersedes DEC-id]` (a decision that replaces another says so: tasks under way that cite the old one get a note)\n- `{g} design {pid} export` commits game-design/ to the branch guild/design/{pid}, never the checkout\n\nVisual tab — the game's look, which every task's context carries (the user drops images and palettes there):\n- `{g} visual {pid}` reads it  ·  `{g} visual {pid} add <file>… [--caption T] [--kind reference|concept|asset]` an image or a palette file  ·  `{g} visual {pid} palette <name> <#rrggbb>…`  ·  `{g} visual {pid} notes <text>`\n- Write the art direction's rules into its notes and palettes before the first asset task; an art director keeps them, and asset tasks name the palette to use.\n\n"));
    let doc = project.and_then(|p| snap.designs.iter().find(|d| d.project_id == p.id)).and_then(|d| d.doc.clone());
    s.push_str(&design_doc_section(doc.as_ref(), &pid));
    s.push_str("Accepting a task merges it into the quest's branch guild/quest/<id>, never into the user's branch. Do not hold that branch until the quest ends: when a batch of tasks is integrated and verified, have it merged into the project's branch (a subagent or a member; after the merge, the project's setup — an engine's import — runs before its checks, as in the worktrees) and tell the user what landed; until then other agents see the old code. A worktree you make yourself for a merge goes in the same step, once the merge is pushed (`git worktree remove`, taking out first any symlink to shared assets): one left behind took 5 GB and, with the rest, stopped the guild from starting work (FB-080).\n\n");
    s.push_str(&format!("Feedback on the guild itself — when something about the guild, a role's prompt, this brief, a harness or your own task writing helps or gets in the way, note it as it happens, with its evidence (quest, task, attempt ids) and its cause; an agent improving the guild reads these later:\n- `{g} feedback new --project {pid} --kind works|fails --cause role|brief|orchestrator|guild|harness|project --title … --evidence … [--cost …] [--proposal …] [--ref ID]…`\n- `{g} feedback list --status open`  ·  `{g} feedback export` (Markdown)  ·  `{g} feedback set <FB-id> --status proposed|applied|discarded [--commit SHA] [--note …]`\nBlame the right cause: a mistake in your own spec is `orchestrator`, not `role`. Never change the guild while a quest runs.\n\n"));
    s.push_str("## The guild now\n\n");
    match project {
        Some(p) => s.push_str(&format!("Project `{}` — {} at {} (quests start from {}).\n", p.id, p.name, p.repo_path, p.target_ref.trim_start_matches("refs/heads/"))),
        None => s.push_str("No project yet: run `guild delegate <repository path>` to add it.\n"),
    }
    s.push_str(&format!("Concurrency: {} at once.\n", snap.concurrency.max(1)));
    let members: Vec<&Member> = snap.members.iter().filter(|m| m.enabled).collect();
    if members.is_empty() { s.push_str("Members: none. Hire the studio the work needs.\n"); }
    for m in members { s.push_str(&format!("- {} (`{}`) — {} on {}{}\n", m.name, m.id, m.roles.join(", "), m.harness, m.model_id.as_ref().map(|x| format!(" · {x}")).unwrap_or_default())); }
    for q in snap.quests.iter().filter(|q| project.is_none_or(|p| q.project_id == p.id) && matches!(q.state, QuestState::Running | QuestState::Paused | QuestState::Blocked)) {
        s.push_str(&format!("Quest `{}` {:?}: {}\n", q.id, q.state, q.title));
        for t in snap.tasks.iter().filter(|t| t.quest_id == q.id) { s.push_str(&format!("  - `{}` [{}] {:?}: {}\n", t.id, t.role, t.state, t.title)); }
    }
    match project.and_then(|p| snap.designs.iter().find(|d| d.project_id == p.id)) {
        Some(d) => s.push_str(&crate::design::prompt_context(d)),
        None => s.push_str("Design: none yet.\n"),
    }
    s.push_str("\nNow answer the user: say in one line that you are ready as the guild's delegate, and carry on with what they asked. If they had asked for nothing, ask what they want to make.\n");
    s
}

/// With a Claude delegate the user edits the design and the visual
/// direction in a Claude Doc; the guild keeps their mirror for the members.
fn design_doc_section(doc: Option<&crate::design::DesignDoc>, pid: &str) -> String {
    let g = "guild";
    let mut s = String::from("## The design lives in a Claude Doc

When your session has Claude Docs tools (a docs connector), the user edits the game design and its look there, not in the guild: one doc, in their language, with two tabs — the design (concept, pillars and their tests, experience, loops, systems with their maturity, open questions each with your default, decisions) and the visual direction (its notes, each palette as a table of swatches with their hex, the reference and concept images uploaded where they are discussed). Questions for the user go in it as a table with a dropdown per answer, never only in the chat.
");
    match doc {
        Some(d) => s.push_str(&format!("- It is {} (the guild reflects it up to rev {}). The app's Design and Visual tabs show the guild's copy, read-only, with a link to it.
", d.url, d.synced_rev.map(|r| r.to_string()).unwrap_or_else(|| "none yet".into()))),
        None => s.push_str(&format!("- Not made yet: make it once, each tab filled from `{g} design {pid} doc` and `{g} visual {pid}` (upload the guild's images), then `{g} design {pid} link <its url>`. From then on the app's Design and Visual tabs point to it.
")),
    }
    s.push_str(&format!("- Only what is settled crosses, either way. In the doc, give each section, decision and question a status the user picks (a dropdown: draft or final); a question is settled when its answer is picked.
- Doc → guild: every time `guild_wait` returns, and before each quest, read the doc since that rev; bring in only what the user made final — a picked answer, a decision or a section marked final — with `design set`, `design system set`, `question resolve`, `decision new`, `visual {pid} notes|palette|add` (an image they put in the doc: download it, then `add`). Drafts stay in the doc; never bring in half an edit.
- Guild → doc: when `guild_status` or `guild_wait` says the doc is behind (a new design version, questions raised or answered, decisions taken — only what the guild settled), write those into the doc.
- Either way, end with `{g} design {pid} synced <the doc's rev>`: the members see only the guild's copy.
- Without Claude Docs tools, the guild's tabs are where the design is edited, as below.

"));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_report_carries_notes_and_retries_and_may_be_empty() {
        let r = parse_round("ok\n```json\n{\"summary\": \"two move, one waits\", \"notes\": [{\"taskId\": \"t2\", \"text\": \"hand over what you have\"}], \"retries\": []}\n```").unwrap();
        assert_eq!((r.summary.as_str(), r.notes.len(), r.notes[0].task_id.as_str(), r.retries.len()), ("two move, one waits", 1, "t2", 0));
        assert_eq!(parse_round("```json\n{\"summary\": \"fine\"}\n```").unwrap().notes.len(), 0);
        assert!(parse_round("no block").is_none());
    }

    #[test]
    fn the_plan_block_leaves_the_reply_and_becomes_tasks() {
        let (reply, plan) = parse("Sure, two steps.\n```json\n{\"title\": \"Poison\", \"tasks\": [{\"id\": \"t1\", \"title\": \"Status\", \"role\": \"gameplay-engineer\"}, {\"id\": \"t2\", \"title\": \"Test\", \"dependsOn\": [\"t1\"]}]}\n```\n");
        assert_eq!(reply, "Sure, two steps.");
        let plan = plan.unwrap();
        assert_eq!(plan.tasks.len(), 2);
        assert_eq!(plan.tasks[1].depends_on, vec!["t1".to_string()]);
    }

    #[test]
    fn the_brief_names_every_role_real_tools_and_the_guild_as_it_is() {
        let project = Project { id: "ember".into(), name: "Ember".into(), repo_path: "/r/ember".into(), target_ref: "refs/heads/main".into(), setup: vec![], verifiers: vec![], playtest: None, play: None, ai_play: None, permitted_programs: vec![], permitted_reads: vec![], permitted_commands: vec![], web: true, merge_union: vec![], threads: None, seed: vec![], created_at: String::new() };
        let m = Member { id: "ada".into(), name: "Ada".into(), roles: vec!["systems-designer".into()], harness: HarnessId::named("claude"), model_id: None, mode: None, role_prompt: String::new(), enabled: true, switched: None };
        let snap = Snapshot { projects: vec![project.clone()], members: vec![m], roles: crate::config::role_catalog(), concurrency: 3, ..Default::default() };
        let b = brief(&snap, Some(&project), "/Applications/A B.app/guild");
        // Structure, not wording: the binary quoted once, the shared task rules, a line per role.
        assert!(b.contains("'/Applications/A B.app/guild'"), "a path with spaces is quoted");
        assert!(b.contains(TASK_RULES));
        for r in crate::config::role_catalog() {
            assert!(b.contains(&format!("- `{}`", r.id)) && !hire_when(&r.id).is_empty(), "role {} has no line", r.id);
        }
        // Every MCP tool it tells the agent to run exists.
        let call: crate::mcp::Call = &|_, _| Err("no service".into());
        let list = crate::mcp::handle(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), call, &|_| {}).unwrap();
        let tools: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        let named: Vec<&str> = b.split("tool ").skip(1).filter_map(|rest| rest.split(|c: char| !(c.is_alphanumeric() || c == '_')).next()).filter(|n| n.starts_with("guild_")).collect();
        assert!(!named.is_empty());
        for n in named { assert!(tools.contains(&n), "the brief names {n}, which the MCP server does not have"); }
        // The guild as it is: its project, members and concurrency.
        assert!(b.contains("/r/ember") && b.contains("`ada`") && b.contains("3 at once"));
    }

    #[test]
    fn a_ruling_is_one_of_its_kinds_choices() {
        let r = parse_ruling("Looks fine.\n```json\n{\"decision\": \"allow\", \"reason\": \"inside its worktree\"}\n```", DecisionKind::Permission, false).unwrap();
        assert_eq!((r.decision.as_str(), r.reason.as_str()), ("allow", "inside its worktree"));
        assert!(parse_ruling("```json\n{\"decision\": \"accept\"}\n```", DecisionKind::Permission, false).is_none(), "accept is not a permission's answer");
        assert!(parse_ruling("```json\n{\"decision\": \"escalate\", \"reason\": \"x\"}\n```", DecisionKind::Candidate, false).is_some());
        assert!(parse_ruling("```json\n{\"decision\": \"escalate\", \"reason\": \"x\"}\n```", DecisionKind::Candidate, true).is_none(), "once the time ran out the orchestrator cannot escalate again");
        assert!(parse_ruling("I would allow it.", DecisionKind::Permission, false).is_none(), "no block, no ruling");
        assert_eq!(DecisionKind::Failure.choices(), &["retry", "escalate"], "a failure is never accepted");
        assert!(DecisionKind::Stall.choices().contains(&"nudge") && !DecisionKind::Stall.choices().contains(&"accept"), "nor is a stall");
    }

    #[test]
    fn the_brief_makes_the_agent_a_delegate_once_the_guild_has_an_orchestrator() {
        let member = |id: &str, role: &str| Member { id: id.into(), name: id.to_uppercase(), roles: vec![role.into()], harness: HarnessId::named("claude"), model_id: None, mode: None, role_prompt: String::new(), enabled: true, switched: None };
        let without = Snapshot { members: vec![member("ada", "gameplay-engineer")], roles: crate::config::role_catalog(), ..Default::default() };
        let b = brief(&without, None, "guild");
        assert!(b.contains("Hire an orchestrator first") && b.contains("--role orchestrator"));
        let with = Snapshot { members: vec![member("ada", "gameplay-engineer"), member("orin", "orchestrator")], roles: crate::config::role_catalog(), ..Default::default() };
        let b = brief(&with, None, "guild");
        assert!(b.contains("You are the guild's delegate") && b.contains("The orchestrator answers the members, not you") && !b.contains("You are the guild's orchestrator") && b.contains("ORIN (`orin`)") && !b.contains("Hire an orchestrator first"));
        // With Claude Docs the design is edited in a doc: made once, then linked and mirrored.
        assert!(b.contains("The design lives in a Claude Doc") && b.contains("design <project> link <its url>"));
        assert!(b.contains("## Stay free to talk") && b.contains("goes to a subagent"), "FB-033");
        let mut design = crate::design::LivingGameDesign { project_id: "p".into(), ..Default::default() };
        design.doc = Some(crate::design::DesignDoc { url: "https://claude.ai/artifact/VzVmi9VGcK1FLEStcbm4e6".into(), synced_rev: Some(308), ..Default::default() });
        let project = Project { id: "p".into(), name: "p".into(), repo_path: "/r/p".into(), target_ref: "refs/heads/main".into(), setup: vec![], verifiers: vec![], playtest: None, play: None, ai_play: None, permitted_programs: vec![], permitted_reads: vec![], permitted_commands: vec![], web: true, merge_union: vec![], threads: None, seed: vec![], created_at: String::new() };
        let linked = Snapshot { designs: vec![design], ..with.clone() };
        let b = brief(&linked, Some(&project), "guild");
        assert!(b.contains("It is https://claude.ai/artifact/VzVmi9VGcK1FLEStcbm4e6 (the guild reflects it up to rev 308)") && b.contains("guild design p synced"), "{b}");
        // The hall's chat never makes the orchestrator its speaker.
        let available = vec![HarnessId::named("claude")];
        assert_eq!(pick(&[member("orin", "orchestrator"), member("ada", "gameplay-engineer")], &available).map(|m| m.id), Some("ada".into()));
    }

    #[test]
    fn a_plain_answer_has_no_plan() {
        assert_eq!(parse("Three quests are running."), ("Three quests are running.".to_string(), None));
        assert!(parse("```json\n{\"title\": \"x\", \"tasks\": []}\n```").1.is_none(), "no tasks, no quest");
    }

    #[test]
    fn a_role_nobody_holds_falls_back() {
        let m = Member { id: "a".into(), name: "A".into(), roles: vec!["gameplay-engineer".into()], harness: HarnessId::named("mock"), model_id: None, mode: None, role_prompt: String::new(), enabled: true, switched: None };
        assert_eq!(role_for("art-director", &[m.clone()]), "gameplay-engineer");
        assert_eq!(role_for("gameplay-engineer", &[m]), "gameplay-engineer");
    }
}
