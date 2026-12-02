/**
 * Evals copy, word for word from the design PRD (Nov 26, 2026) and its mockups
 * (docs/superpowers/specs/2026-11-27-evals-redesign.md). Money names what it is less of; every headline keeps its
 * task count; reasons are plain, never codes.
 */
import type { CantReason, Difficulty, Label, Outcome, WorkType } from './types'

const s = (n: number, word: string, plural = `${word}s`) => `${n} ${n === 1 ? word : plural}`

export const copy = {
  title: 'Evals',
  description:
    'Turn finished Claude Code sessions into tasks with tests, then see which models can do the same work for less.',
  adminDescription: 'Find where cheaper models can take over your organisation’s coding work.',
  leadDescription: (team: string) =>
    `Find where cheaper models can take over your team’s coding work. You see sessions from ${team}.`,
  newEval: 'New eval',
  settings: 'Eval settings',
  loading: 'Loading evals…',
  failed: 'Couldn’t load evals.',
  retry: 'Retry',
  absent: 'Evals need a newer Open Runtime server',
  absentBody: 'This server doesn’t have the evals routes yet.',

  home: {
    building: 'Building now',
    buildingLine: (sessions: number, done: number, minutes: string) =>
      `Building tasks from ${s(sessions, 'session')}: ${done} done, ${sessions - done} to go · about ${minutes} left`,
    viewProgress: 'View progress',
    all: 'All evals',
    latest: 'Latest first',
    oldest: 'Oldest first',
    sort: 'Sort',
    allRepos: 'All repositories',
    allModels: 'All models',
    allTeams: 'All teams',
    repo: 'Repository',
    model: 'Model',
    team: 'Team',
    noMatch: 'No evals match these filters.',
    none: 'No evals yet. Pick finished Claude Code sessions and see which models can do the same work for less.',
    was: (name: string) => `was “${name}”`,
    by: (owner: string) => `by ${owner}`,
    teamEvals: 'Team evals',
    teamHint:
      'The evals other people ran. Open one to see it as they do; only they can change or run it.',
    against: (n: number, baseline: string) => `${s(n, 'model')} against ${baseline}`,
    vsOriginal: 'compared with the original session',
    baselineChip: 'Baseline',
    solvedOf: (solved: number, of: number) => `Solved ${solved} of ${of}`,
    baselineRow: 'baseline',
    vsBaseline: (sign: string, pct: number) => `${sign}${pct}% vs baseline`,
    vsOriginalRow: 'vs original session',
    vsOriginalPct: (sign: string, pct: number) => `${sign}${pct}% vs original`,
    unsolved: 'not solved',
    originalSession: 'Original session',
    realFix: 'Real fix',
    reference: 'reference',
    openResults: (name: string) => `Open results for ${name}`,
    viewResults: 'View results',
    sampleSub: (
      tasks: number,
      sample: number,
      teams: number,
      repos: number,
      models: number,
      baseline: string,
    ) =>
      `${s(tasks, 'task')} from a sample of ${sample} sessions · ${s(teams, 'team')} · ${s(repos, 'repository', 'repositories')} · ${s(models, 'model')} against ${baseline}`,
    readyToRun: (n: number) => `${s(n, 'task')} ready to run. Pick models and run them.`,
    today: 'Today',
    projected: (v: string) => ` Projected saving if teams move matching work: about ${v} a month.`,
  },

  readOnly: {
    banner: (owner: string) => `${owner}’s eval.`,
    bannerRest: 'You see it as they do; only they can rename it, run it or retry its tasks.',
    noRuns: 'No models have been run on these tasks yet.',
  },

  coverage: {
    sessions: 'Claude Code sessions this month',
    acrossTeams: (n: number) => `across ${s(n, 'team')}`,
    inTeam: (team: string) => `in ${team}`,
    built: 'Already built into tasks',
    builtPct: (pct: number) => `${pct}% of sessions`,
    evals: 'Evals',
    scheduled: (n: number) => `${n} scheduled`,
    routed: 'Claude Code routed through Nasiko',
    engineers: 'engineers',
  },

  schedule: {
    title: 'Scheduled',
    active: 'Active',
    paused: 'Paused',
    line: (every: string, max: number, cap: string, models: string[], baseline: string) =>
      `Every ${every} · adds up to ${max} new sessions · build cap ${cap} · re-runs ${listOf(models)} against ${baseline}`,
    last: (added: number, became: number, next: string) =>
      `Last Monday: ${added} sessions added, ${became} became tasks. Next run ${next}.`,
    pause: 'Pause',
    resume: 'Resume',
    edit: 'Edit',
  },

  steps: {
    label: 'New eval steps',
    pick: 'Pick sessions',
    build: 'Build tasks and pick models',
    results: 'Results',
    scope: 'Choose scope',
    sampleOrPick: 'Sample or pick',
    selected: (n: number) => `${n} selected`,
    perSession: 'About 10 min per session',
    compared: 'Models compared on the same tasks',
    buildingLeft: (minutes: string) => `Building · about ${minutes} left`,
    tasksModels: (t: number, m: number) => `${s(t, 'task')} × ${s(m, 'model')}`,
    ranOn: (date: string) => `Run on ${date}`,
    sampleOf: (n: number) => `Sample of ${n}`,
    sessionsCount: (n: string) => `${n} sessions`,
    stepOf: (n: number, of: number) => `Step ${n} of ${of}`,
  },

  setup: {
    notRunning: 'This server doesn’t run evals, so an eval can’t be built here.',
    github: {
      title: 'Connect GitHub to build evals.',
      body: 'Each session is matched to its commit in the session’s repository, read through your GitHub account.',
      action: 'Connect GitHub',
      waiting: 'Waiting for GitHub…',
      blocked: 'Your browser blocked the GitHub window.',
      openIt: 'Open GitHub sign-in',
      failed: 'GitHub sign-in couldn’t start.',
    },
  },
  pick: {
    explainer:
      'We match each session to the commit it produced and turn its request, fix and tests into a task. Then other models try the same task. Building takes about 10 minutes per session, and you can leave while it runs.',
    title: 'Pick sessions',
    hint: 'Only sessions that produced a commit with tests can become tasks.',
    quick: 'Quick picks',
    last30: 'All ready from last 30 days',
    expensive: 'Most expensive ready',
    expensiveNote:
      'Expensive sessions lean towards harder tasks, so results from this pick will look worse than average.',
    oneRepo: 'One repo…',
    search: 'Search sessions',
    ready: 'Ready',
    all: 'All',
    show: 'Show',
    selectAll: 'Select all shown',
    select: (title: string) => `Select ${title}`,
    session: 'Session',
    repository: 'Repository',
    started: 'Started',
    turns: 'Turns',
    estCost: 'Est. cost',
    canBecome: 'Can it become a task?',
    long: 'Long back-and-forth: harder to replay fairly',
    showingReady: (shown: number, of: number) => `Showing ${shown} of ${of} ready sessions`,
    showingAll: (shown: number, of: number) => `Showing ${shown} of ${of} sessions`,
    previous: 'Previous',
    next: 'Next',
    noneSelected: 'No sessions selected',
    noneCan: (n: number) => `${n} selected · none can become tasks`,
    summary: (total: number, others: number, ready: number, time: string, lo: number, hi: number) =>
      `${total} selected${others ? ` (${others} on other pages)` : ''} · ${ready} can become tasks · about ${time} to build · expect around ${lo}–${hi} runnable tasks`,
    warnLong: (time: string) =>
      `This will take about ${time}. You can leave while it builds; we’ll notify you when tasks are ready.`,
    clear: 'Clear',
    build: (n: number) => `Build tasks from ${s(n, 'session')}`,
    noMatch: 'No sessions match.',
  },

  label: {
    ready: 'Ready',
    no_tests: 'No tests in commit',
    no_code: 'No code changes',
    no_commit: 'No matching commit',
    agent: 'Agent sessions aren’t supported',
    codex: 'Codex sessions aren’t supported yet',
  } satisfies Record<Label | 'agent' | 'codex', string>,

  build: {
    name: 'Eval name',
    nameHelp: 'You can rename it later.',
    rename: 'Rename',
    save: 'Save',
    cancel: 'Cancel',
    notice: (sessions: number, minutes: string) =>
      `Building tasks from ${s(sessions, 'session')} · about ${minutes} left.`,
    noticeRest: 'You can leave this page. We’ll notify you here when tasks are ready.',
    emailMe: (email: string) => `Also email me at ${email}`,
    tasks: 'Tasks',
    stagesHint:
      'Each session goes through five stages: find the commit, write the request, build the code, check the tests, check fairness.',
    stages: [
      'Finding the commit',
      'Writing the request',
      'Building the code',
      'Checking the tests',
      'Checking fairness',
    ],
    became: (title: string) => `Became “${title}”`,
    step: (stage: string, n: number, minutes: number | null) =>
      `${stage} · step ${n} of 5${minutes ? ` · about ${minutes} min` : ''}`,
    queued: 'Queued',
    chip: { ready: 'Ready', building: 'Building', cant_use: 'Can’t use', queued: 'Queued' },
    pickWhile: 'Pick models while tasks build.',
    runLater: 'You can run once building finishes. We’ll notify you.',
    run: 'Run evals',
    back: 'Back',
    toastTitle: 'Tasks ready',
    toastBody: (name: string, n: number) => `${name}: ${s(n, 'task')} ready to run.`,
    dismiss: 'Dismiss',
    open: 'Open',
  },

  ready: {
    funnel: (sessions: number, became: number, ready: number) => [
      s(sessions, 'session'),
      `${became} became tasks`,
      `${ready} ready to run`,
    ],
    tasksHint:
      'Each task is a request from a session, the real fix, and the tests that prove it. Only tasks whose tests pass on the real fix can run.',
    readyToRun: 'Ready to run',
    requestLabel: 'Request the model will get',
    tests: (n: number, keep: number) => `${s(n, 'new test')} must pass · ${keep} must keep passing`,
    fromSession: (title: string) => `From session: ${title}`,
    cantUse: (n: number) => `Can’t use (${n})`,
    notCounted: 'Not counted in results',
    fromSessionTitle: '(title from the session)',
    noReady:
      'No task can run yet. Retry the ones that failed for a temporary reason, or pick other sessions.',
    every: 'Every ticked task runs on every ticked model.',
    run: (t: number, m: number, time: string, cost: string) =>
      `Run ${s(t, 'task')} on ${s(m, 'model')} · about ${time} · about ${cost}`,
    runBare: 'Run',
    running: 'Running…',
    runFailed: 'The run didn’t start. Try again.',
    retrying: 'Retrying. We’ll notify you here when it’s done.',
  },

  reason: {
    gold_does_not_build: 'Can’t test: the original fix doesn’t build here.',
    fetch_failed: 'Couldn’t fetch the code from GitHub. This is usually temporary.',
    needs_services: 'Its tests need a database, which can’t run in the test sandbox.',
    tests_already_pass: 'The tests already passed before the fix, so they can’t prove it.',
    unfair_tests:
      'The reviewer model found the tests unfair: one checks exact error wording the request never mentions, so a correct fix could fail.',
    no_tests: 'No tests in commit',
    no_code: 'No code changes',
    no_commit: 'No commit on GitHub matches this session’s work.',
    flaky_tests: 'Its tests passed and failed on identical runs, so they can’t judge a fix.',
    unclear_request: 'The request isn’t clear enough to say what a correct fix is.',
    needs_review:
      'No reviewer model judged this task: a person decides (nasiko eval review in the CLI).',
    unsupported: 'Only Rust (Cargo) repositories can be tested so far.',
  } satisfies Record<CantReason, string>,
  reasonShort: {
    gold_does_not_build: 'the original fix doesn’t build here',
    fetch_failed: 'couldn’t fetch the code',
    needs_services: 'tests need a database',
    tests_already_pass: 'tests already passed',
    unfair_tests: 'tests judged unfair',
    no_tests: 'no tests in commit',
    no_code: 'no code changes',
    no_commit: 'no matching commit',
    flaky_tests: 'tests are flaky',
    unclear_request: 'request unclear',
    needs_review: 'needs a person’s review',
    unsupported: 'not a Rust repository',
  } satisfies Record<CantReason, string>,
  action: {
    retry: 'Retry',
    buildSettings: 'Check build settings',
    learnMore: 'Learn more',
  },

  models: {
    title: 'Models',
    intro:
      'Models from the providers you’ve connected. Prices are per million tokens, input / output.',
    baseline: 'Baseline',
    originalSessions: 'Your original sessions',
    originalFor: (n: number) => `for the ${n} ticked ${n === 1 ? 'task' : 'tasks'}`,
    originalSoFar: 'for the tasks built so far',
    originalWhy:
      'Every model is compared with what the session that did the work cost. That cost includes the engineer’s back-and-forth.',
    compareAgainst: 'Compare against',
    price: (input: number, output: number) => `$${input.toFixed(2)} / $${output.toFixed(2)}`,
    setup: (name: string) => `setup: ${name}`,
    builder: 'This model wrote or checked these tasks, so its score will be inflated.',
    noPrice: 'no price set',
    noPriceWhy: 'No price set, so costs can’t be compared.',
    addPrice: 'Add a price',
    connectAnother: 'Connect another provider',
    advanced: 'Advanced',
    attempts: 'Run each task 3 times for steadier results (3× the cost)',
    limits: 'Limits per attempt: 150 steps · 45 minutes',
  },

  results: {
    running: (done: number, total: number) =>
      `Still running: ${done} of ${s(total, 'attempt')} finished. Results fill in as attempts are graded; you can leave this page.`,
    runLine: (date: string, tasks: number, desc: string) =>
      `Run on ${date} · ${s(tasks, 'task')} · ${desc}`,
    againstBaseline: (n: number, baseline: string) =>
      `${s(n, 'model')} against the ${baseline} baseline`,
    history: 'Run history',
    historyItem: (date: string, models: string[], latest: boolean) =>
      `${date} · ${models.join(', ')}${latest ? ' (latest)' : ''}`,
    headline: (
      model: string,
      matched: number,
      baseSolved: number,
      base: string,
      pct: number,
      less: boolean,
    ) =>
      `${model} solved ${matched === baseSolved && baseSolved > 3 ? `all ${baseSolved}` : `${matched} of the ${baseSolved}`} tasks ${base} solved, at ${pct}% ${less ? 'lower' : 'higher'} cost.`,
    headlineSub: (cost: string, base: string, tasks: number, diff: string, less: boolean) =>
      `${cost} instead of ${base} for the same ${tasks === 1 ? 'task' : s(tasks, 'task')}: ${diff} ${less ? 'less' : 'more'}.`,
    originalHeadline: (model: string, solved: number, tasks: number, pct: number, less: boolean) =>
      `${model} solved ${tasks === 1 ? 'this task' : `${solved} of ${s(tasks, 'task')}`} at ${pct}% ${less ? 'lower' : 'higher'} cost than the original session.`,
    noBaseHeadline: (model: string, solved: number, tasks: number) =>
      tasks === 1
        ? solved
          ? `${model} solved this task.`
          : `${model} didn’t solve this task.`
        : `${model} solved ${solved} of ${s(tasks, 'task')}.`,
    noBaseSub: (cost: string, original: string) =>
      `It cost ${cost}. The original session cost ${original}.`,
    noBaseNote:
      'Compared with the original session only: an engineer guided it, and no baseline model was re-run.',
    compare: 'Compare models',
    seeModels: 'Compare models',
    sortBy: 'Sort by',
    savings: 'Savings',
    solved: 'Tasks solved',
    baselineCost: 'Baseline cost',
    less: (v: string, pct: number) => `${v} less than baseline · −${pct}%`,
    more: (v: string, pct: number) => `${v} more than baseline · +${pct}%`,
    originalCost: (v: string) => `Original session: ${v}`,
    solvedOf: (solved: number, tasks: number) => `Solved ${solved} of ${s(tasks, 'task')}`,
    matched: (m: number, of: number) => ` · matched ${m} of ${of}`,
    perSolved: (v: string) => `${v} per solved task`,
    noneSolved: 'No tasks solved',
    inflated: 'Score may be inflated: this model also wrote or checked this task.',
    inHeadline: 'Shown in the headline',
    byDifficulty: 'Solved by difficulty',
    byDifficultyHint: 'Where a cheaper model keeps up, and where it falls behind.',
    bandLabel: (band: string, tasks: number) =>
      `${band} · ${tasks} ${tasks === 1 ? 'task' : 'tasks'}`,
    bandValue: (solved: number, tasks: number, pct: number) => `${solved} of ${tasks} · ${pct}%`,
    keepsUp: (model: string, base: string) => `${model} keeps up with ${base} at every difficulty.`,
    takeaway: (
      model: string,
      base: string,
      keeps: string,
      keepsGap: number,
      drops: string,
      dropsGap: number,
    ) =>
      keepsGap <= 2
        ? `${model} keeps up with ${base} on ${keeps}, and falls ${dropsGap} points behind on ${drops}.`
        : `${model} is ${keepsGap} points behind ${base} on ${keeps}, and ${dropsGap} points behind on ${drops}.`,
    chartTitle: 'Cost against tasks solved',
    chartHint: 'Left of the dashed line costs less than the baseline. Higher solved more.',
    chartLabel: 'Chart of each model’s total cost against the share of tasks it solved',
    solvedAxis: 'Tasks solved',
    dotTitle: (model: string, cost: string, solved: number, tasks: number) =>
      `${model}: ${cost}, ${solved} of ${tasks} solved`,
    model: 'Model',
    totalCost: 'Total cost',
    vsBaseline: 'vs baseline',
    solvedCol: 'Solved',
    perSolvedCol: 'Per solved task',
    matchedShort: (n: number) => `matched ${n}`,
    listFoot:
      'Solved means every new test passes and nothing that passed before breaks. Matched counts the tasks the baseline also solved.',
    focus: (model: string) => `Show ${model} in the headline`,
    byTask: 'By task',
    lowestHint: '“Lowest cost” marks the cheapest model that solved each task.',
    task: 'Task',
    original: 'Original session',
    baselineCol: (model: string) => `${model} (baseline)`,
    realFix: 'Real fix',
    sessionLen: (min: number) => `${min} min session, incl. engineer`,
    lowest: 'Lowest cost',
    solvedOutcome: 'Solved',
    allTasks: (n: number, shown: number) => (shown < n ? `All ${n} tasks` : 'All tasks'),
    ofSolved: (solved: number, tasks: number) => `${solved} of ${tasks} solved`,
    showing: (shown: number, of: number) => `Showing ${shown} of ${of} tasks`,
    footnote:
      'Solved means every new test passes and nothing that passed before breaks. Costs come from the Nasiko router. The original session is the real fix; its length includes the engineer’s time, so it isn’t compared with agent time.',
    openTask: (task: string, model: string) => `${task}: ${model}’s attempt`,
    exportPdf: 'Export PDF',
    share: 'Share report',
    shared: 'Link copied. Sharing outside your organisation isn’t available yet.',
    testAnother: 'Test another model on these tasks',
  },

  outcome: {
    no_patch: 'Gave up without editing code',
    budget: 'Ran out of steps',
    agent_crashed: 'Stopped before saving its changes; run it again',
    patch_failed: 'Its changes couldn’t be applied',
    build_failed: 'Code no longer compiles',
    regression: 'Broke existing tests',
    tests_failed: 'New tests still fail',
    infra_error: 'Our setup failed, not the model; run it again',
  } satisfies Record<Outcome, string>,
  broke: (n: number) => `Broke ${s(n, 'existing test')}`,

  routing: {
    setUp: 'Set up LLM routing for Claude Code',
    setUpBody:
      'Run this once in your terminal to send Claude Code’s requests through the Nasiko LLM router. No router yet? It helps you create one.',
    command: 'nasiko connect claude-code --router',
    copy: 'Copy',
    copied: 'Copied',
    connected: 'Connected',
    routesThrough: (router: string) => `Claude Code routes through ${router}`,
    routesBody: (router: string, base: string, model: string) =>
      `${router} sends every request to ${base}. ${model} isn’t in it yet.`,
    openRouter: 'Open router',
    inRouter: (model: string, router: string) => `${model} is in ${router}`,
    since: (date: string, model: string) =>
      `Since ${date}, Claude Code requests routed to ${model}.`,
    requests: 'Requests',
    saved: 'Saved',
    fellBack: 'Fell back',
    viewMonitor: 'View in Monitor',
  },

  drawer: {
    from: (difficulty: string, session: string) =>
      `Task · ${difficulty} · from session “${session}”`,
    switch: 'Model',
    solved: 'Solved',
    notSolved: 'Not solved',
    request: 'The request it got',
    result: (r: string) => `Result: ${r}`,
    solvedResult: 'solved',
    notSolvedResult: (why: string) => `not solved, ${why.charAt(0).toLowerCase()}${why.slice(1)}`,
    newTests: 'New tests',
    existingTests: 'Existing tests',
    pass: (p: number, t: number) => `${p} of ${t} pass`,
    broke: 'Broke:',
    diffs: (model: string) => `Real fix next to ${model}’s fix`,
    realFix: 'Real fix',
    noEdit: 'No changes: it gave up without editing code.',
    steps: 'What the agent did',
    step: 'Step',
    time: 'Time',
    tokens: 'Tokens',
    cost: 'Cost',
    input: 'Input',
    output: 'Output',
    tokensN: (n: string) => `${n} tokens`,
    fromRouter: (v: string) => `${v} (from the router)`,
    openTrace: 'Open trace',
    close: 'Close',
    loading: 'Loading the task…',
    failed: 'Couldn’t load this task.',
  },

  /** A band inside a sentence: "on tasks under 15 min". */
  difficultyPhrase: {
    under_15: 'tasks under 15 min',
    '15_60': 'tasks of 15 min to 1 hour',
    over_60: 'tasks over 1 hour',
  } satisfies Record<Difficulty, string>,

  difficulty: {
    under_15: 'Under 15 min',
    '15_60': '15 min – 1 hour',
    over_60: 'Over 1 hour',
  } satisfies Record<Difficulty, string>,

  work: {
    bug_fix: 'Bug fix',
    feature: 'Feature',
    review: 'Review, no code',
    refactor: 'Refactor',
    tests: 'Tests',
    unknown: 'Unknown',
  } satisfies Record<WorkType, string>,
  est: 'est.',

  admin: {
    scopeTitle: 'Which work should this eval cover?',
    scopeHint: 'Narrow it first; you’ll sample or pick sessions next.',
    teams: 'Teams',
    leadLocked: 'Team leads see their own team’s sessions.',
    people: 'People',
    everyone: 'Everyone in the selected teams',
    choosePeople: 'Choose people…',
    repos: 'Repositories',
    dates: 'Date range',
    last7: 'Last 7 days',
    last30: 'Last 30 days',
    last90: 'Last 90 days',
    harness: 'Harness',
    claudeCode: 'Claude Code',
    codexSoon: 'Codex · not supported yet',
    inScope: 'In this scope',
    updates: 'Updates as you change the scope',
    sessions: 'Sessions',
    spend: 'Spend',
    changed: 'Changed code',
    changedNote: 'the rest can’t become tasks',
    alreadyBuilt: 'Already built',
    builtNote: 'won’t be built again',
    workType: 'Work type, estimated from session titles',
    scopeBar: (sessions: string, changed: string) => [
      `${sessions} sessions in scope`,
      ` · ${changed} changed code`,
    ],
    cancel: 'Cancel',
    nextSample: 'Next: sample or pick',
    sample: 'Sample',
    pickSessions: 'Pick sessions',
    mode: 'Sample or pick',
    size: 'Sample size',
    sizeValue: (n: number) => `${n} sessions`,
    spread: 'Spread the sample across',
    spreadRepos: 'Repositories',
    spreadTeams: 'Teams',
    spreadCost: 'Cost: under $2, $2–10, over $10',
    spreadWork: 'Work type (estimated)',
    leaveOut: 'Leave out',
    skipBuilt: 'Sessions already built',
    skipNoCode: 'Sessions that didn’t change code',
    spending: 'Spending',
    stopAt: 'Stop building if build costs pass',
    overLimit: (limit: string) =>
      `Over your team’s ${limit} limit, so this needs an admin’s approval before it starts.`,
    repeat: 'Repeat',
    weekly: 'Keep adding new sessions from this scope every week',
    weeklyLine:
      'Every Monday · up to 30 new sessions · build cap $40 · re-run the same models when new tasks are ready',
    preview: 'Preview of the sample',
    inSample: 'In sample',
    inScopeCol: 'In scope',
    costBands: (a: number, b: number, c: number) =>
      `Cost: ${a} under $2 · ${b} at $2–10 · ${c} over $10`,
    workBands: (bug: number, feat: number, ref: number, tests: number, unk: number) =>
      `Work type (est.): ${bug} bug fix · ${feat} feature · ${ref} refactor · ${tests} tests · ${unk} unknown`,
    estimate: (time: string, cost: string, lo: number, hi: number) =>
      [
        `About ${time} to build`,
        `, 4 at a time, in the background. About ${cost} for rewriting and checking. Expect around ${lo}–${hi} runnable tasks.`,
      ] as const,
    sampleBar: (n: number, time: string) =>
      [`Sample of ${n} sessions`, ` · about ${time} to build`] as const,
    buildSample: (n: number) => `Build a sample of ${n}`,
    requestApproval: 'Request approval',
    approvalSent: 'Approval requested. We’ll notify you when an admin answers.',
    groupBy: 'Group by',
    byRepo: 'Repository',
    byTeam: 'Team',
    byPerson: 'Person',
    allPeople: 'All people',
    anyWork: 'Any work type',
    anyStatus: 'Any status',
    moreFilters: 'More filters',
    moreFiltersNote: 'More filters: original model, cost band, session length, changed code, date.',
    person: 'Person',
    team: 'Team',
    workCol: 'Work type',
    cost: 'Cost',
    status: 'Status',
    groupLine: (sessions: number, spend: string, built: number) =>
      ` · ${sessions} sessions · ${spend} this month · ${built ? `${built} built` : 'none built'}`,
    selectGroup: (name: string) => `Select every session in ${name}`,
    pickBar: (n: number, time: string) =>
      `${n} selected · ${n === 1 ? 'not tried' : 'all not tried'} · about ${time} to build`,
    statusLabel: {
      not_tried: 'Not tried',
      building: 'Building',
      in_eval: (name: string) => `In eval · ${name}`,
      cant_use: (why: string) => `Can’t use: ${why}`,
    },
    statusFilter: { not_tried: 'Not tried', in_eval: 'In an eval', cant_use: 'Can’t use' },
    resultsSub: (tasks: number, sample: number, teams: string[]) =>
      `${s(tasks, 'task')} from a sample of ${sample} sessions across ${listOf(teams)}.`,
    resultsSubTeam: (tasks: number, team: string, repo: string) =>
      `${s(tasks, 'task')} from ${team}’s sessions in ${repo}.`,
    projection: (v: string, who: string) => `About ${v} a month if ${who} matching work`,
    projectionWho: { org: 'teams move', team: (t: string) => `${t} moves` },
    rough: 'Rough projection. How it’s worked out is below the table.',
    byTeamTitle: 'By team and repository',
    exactNote: 'Difficulty and task type come from the build, not the title estimate.',
    cols: {
      team: 'Team · repository',
      tasks: 'Tasks',
      baseSolved: (b: string) => `${b} solved`,
      matched: (m: string) => `${m} matched`,
      vs: (b: string) => `vs ${b}`,
      spend: 'Spend this month',
      saving: 'Saving a month',
    },
    allTeamsRow: 'All teams',
    about: (v: string) => `about ${v}`,
    formula: (base: string, model: string) =>
      `Projected saving = this month’s Claude Code spend × share of ${base}’s tasks ${model} matched × cost difference. It assumes next month’s work looks like this sample, and rows with few tasks are rough.`,
    whoRoutes: 'Who routes Claude Code through Nasiko',
    connectedOf: (c: number, e: number) => `${c} of ${e} engineers connected`,
    whoRoutesBody:
      'Savings only reach engineers whose Claude Code sends requests through the Nasiko router.',
    engineers: 'Engineers',
    connectedCol: 'Connected',
    router: 'Router',
    runOnce: 'Engineers run this once in their terminal',
    defaultRouter: 'Router new connections use by default',
    setByAdmin: (r: string) => `${r} · set by your admin`,
    sendSetup: (n: number) => `Send setup instructions to ${n} engineers`,
    sendConfirmTitle: 'Send setup instructions?',
    sendConfirmBody: (n: number) =>
      `${n} engineers who aren’t connected yet get the connect command and a link to these results.`,
    send: 'Send',
    sent: (n: number) => `Setup instructions sent to ${n} engineers.`,
  },

  settingsPage: {
    title: 'Eval settings',
    description: 'Organisation-wide rules for evals. Only admins can change these.',
    adminsOnly: 'Only admins can see Eval settings.',
    visibility: 'Who can see whose sessions',
    vis: {
      scoped: 'Admins see everyone’s; team leads see their team’s; engineers see their own',
      leads_all: 'Admins and team leads see everyone’s; engineers see their own',
      own: 'Everyone sees only their own',
    },
    providers: 'Which providers may receive each repository’s code',
    providersHint:
      'Tasks include code and the engineer’s rewritten request. A repository is left out of evals until at least one provider is allowed.',
    providerNames: {
      anthropic: 'Anthropic',
      nebius: 'Nebius Token Factory',
      openai: 'OpenAI',
      local: 'Local models',
    },
    allow: (provider: string, repo: string) => `Send ${repo} to ${provider}`,
    spending: 'Spending',
    budget: 'Monthly eval budget',
    leadLimit: 'Team lead limit per eval',
    over: 'Over the limit',
    overOptions: { approval: 'Needs an admin’s approval', blocked: 'Blocked' },
    used: (used: string, budget: string) => `This month: ${used} of ${budget} used.`,
    log: 'Which provider saw which repository',
    export: 'Export',
    date: 'Date',
    eval: 'Eval',
    providersCol: 'Providers',
    notify: 'Tell engineers when their sessions are used',
    notifySwitch: 'Notify engineers when their sessions become tasks',
    preview:
      'Preview: “3 of your Claude Code sessions were used in the eval Organisation sample · Nov 24. Your typed requests were rewritten with secrets removed; the code and tests were sent to Anthropic and Nebius Token Factory.”',
    saved: 'Saved',
  },

  entry: {
    monitorTitle: (spend: string, sessions: number) =>
      `You spent ${spend} on Claude Code in the last 30 days, across ${sessions} sessions.`,
    monitorBody:
      'See which of these tasks a cheaper model could do, checked against the tests that came with each fix.',
    notNow: 'Not now',
    test: 'Test on cheaper models',
    bulk: (n: number, ready: number) => [`${n} selected`, ` · ${ready} can become tasks`] as const,
    testOther: 'Test on other models',
    clear: 'Clear',
    selectRow: (title: string) => `Select ${title} for an eval`,
    unsupported: (harness: string) => `${harness} sessions aren’t supported yet`,
  },
}

export function listOf(items: readonly string[]): string {
  if (items.length <= 1) return items.join('')
  return `${items.slice(0, -1).join(', ')} and ${items.at(-1)}`
}
