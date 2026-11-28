# Voice-over (about 3 minutes, about 420 words)

Read at a calm pace. Each block matches one shot. Numbers are from our real run.

---

**[Shot 1: Claude Code, typing `/model`, then `/effort`] 0:00–0:20**

Every Claude Code session runs on two settings: the model, Haiku, Sonnet or Opus, and the effort,
low, medium or high. Bigger models and more effort cost more. Most teams pick by feel, because
nothing measures whether a cheaper setting is good enough on their own code.

**[Shot 2: Nasiko Evals page, Model and Effort columns] 0:20–0:45**

We added this to Nasiko. The Nasiko session reporter now records the effort of every Claude Code
call. On the Evals page, each session shows its model and effort next to its cost.

**[Shot 3: GitHub branches, then the Effort advice card] 0:45–1:20**

To test it on our own work, we took three real tasks from a Rust project. We ran each task in
Claude Code from the same commit at four settings: Opus at high effort, Opus at low, Sonnet at
low and Haiku at low. Opus at high cost thirty-two cents a session. Sonnet at low cost sixteen.
Haiku at low cost one cent.

**[Shot 4: dataset of verified tasks; terminal `nasiko eval settings-advice`] 1:20–1:50**

Cheaper is only useful if the work is still correct. Nasiko turned the sessions into a dataset
and ran each one's tests in an isolated sandbox. Opus passed every time. Sonnet at low passed
every time too. Haiku passed two of three. So the advice is: Sonnet at low effort is enough,
fifty-one percent cheaper than Opus at high. Haiku is cheaper still, but it failed a task, so
Nasiko does not recommend it. The tool also says the sample is small, and asks for more data
before a team changes its default.

**[Shot 5: `docs/examples/effort-gate.yml`, gate exit code] 1:50–2:15**

To protect that decision, `nasiko eval gate` runs in CI. It fails the build when a cheaper
setting solves fewer tasks than the current one, beyond the allowed drop and beyond statistical
noise.

**[Shot 6: before and after the paste fix; "not run: provider limit"] 2:15–2:45**

On real data we also found two problems that made results wrong. First, Claude Code stores a
pasted prompt inside a tag, and Nasiko threw that text away. Eight of our nine sessions were
lost. We fixed it. Second, when a provider rate-limited the agent, Nasiko counted the attempt as
a model failure. Now it shows "not run", and the success rate stays honest.

**[Shot 7: Router configs with low, medium, high] 2:45–3:00**

Effort also works for any model behind the Nasiko router, for OpenAI-compatible providers and
for Anthropic. Measure, decide, and protect: the right effort for your own work.
