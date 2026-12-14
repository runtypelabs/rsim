import { FULL_SHA, renderVerificationBlock } from './verification-block.mjs'

export const GH_ATTACH_MAX_FILES = 20
export const UPLOAD_MODES = ['auto', 'attach', 'ref']
export const EVIDENCE_FOOTER = '_Captured with `scripts/cli-sim/cli.mjs` (wterm + real PTY + Playwright)._'

export const SCENARIOS = {
  'showcase-run': {
    id: 'showcase-run',
    title: 'Showcase comparison table',
    summary: 'Run examples/showcase.toml in a wide 132×38 terminal and verify the table, release lines, and artifacts.',
    mode: 'pty',
    cols: 132,
    rows: 38,
    expectedExit: 0,
    displayCommand: 'rsim run examples/showcase.toml --pricing-source none --no-cache',
  },
  'narrow-run': {
    id: 'narrow-run',
    title: 'Narrow terminal run',
    summary: 'Run examples/showcase.toml in an 80×40 terminal to preview wrapping and narrow-pane readability.',
    mode: 'pty',
    cols: 80,
    rows: 40,
    expectedExit: 0,
    displayCommand: 'rsim run examples/showcase.toml --pricing-source none --no-cache',
  },
  'run-plan': {
    id: 'run-plan',
    title: 'Dry-run execution plan',
    summary: 'Preview the schedule with --plan and verify that zero run artifacts are written to --out-dir.',
    mode: 'pty',
    cols: 124,
    rows: 16,
    expectedExit: 0,
    displayCommand: 'rsim run examples/showcase.toml --plan --pricing-source none --no-cache',
  },
  'saved-diff': {
    id: 'saved-diff',
    title: 'Saved run diff (abstained)',
    summary: 'Compare baseline vs policy_checked from a saved showcase run and verify exit 3 and abstained summary.',
    mode: 'pty',
    cols: 124,
    rows: 18,
    expectedExit: 3,
    displayCommand: 'rsim diff seed-run seed-run --baseline-variant baseline --candidate-variant policy_checked',
  },
  'diagnose-pack': {
    id: 'diagnose-pack',
    title: 'Simpack context diagnosis',
    summary: 'Inspect a saved .simpack.json with rsim diagnose and verify context boxes and kv-cache prefix lint.',
    mode: 'pty',
    cols: 124,
    rows: 16,
    expectedExit: 0,
    displayCommand: 'rsim diagnose seed-run/packs/policy_checked_eligible_refund_t0.simpack.json',
  },
  'headless-json': {
    id: 'headless-json',
    title: 'Headless piped JSON',
    summary: 'Run examples/showcase.toml --json through pipes and verify clean JSON with zero ANSI escapes.',
    mode: 'headless',
    cols: 100,
    rows: 24,
    expectedExit: 0,
    displayCommand: 'rsim run examples/showcase.toml --pricing-source none --no-cache --json',
  },
}

export const CONTROLS = {
  'missing-artifact': {
    id: 'missing-artifact',
    scenario: 'showcase-run',
    description: 'Drop persisted report.json and report.html from the observed artifacts.',
  },
  'empty-screen': {
    id: 'empty-screen',
    scenario: 'narrow-run',
    description: 'Blank the rendered narrow terminal screen text.',
  },
  'dry-run-wrote-files': {
    id: 'dry-run-wrote-files',
    scenario: 'run-plan',
    description: 'Record an unexpected report.json inside the dry-run output directory.',
  },
  'wrong-exit-code': {
    id: 'wrong-exit-code',
    scenario: 'saved-diff',
    description: 'Report exit 0 instead of exit 3 for an insufficient-evidence saved diff.',
  },
  'ansi-in-json': {
    id: 'ansi-in-json',
    scenario: 'headless-json',
    description: 'Prefix piped --json stdout with an ANSI color escape sequence.',
  },
  'cursor-hidden': {
    id: 'cursor-hidden',
    scenario: 'showcase-run',
    description: 'Leave HIDE_CURSOR (ESC[?25l) active without a trailing SHOW_CURSOR.',
  },
}

/** Whether every HIDE_CURSOR (`ESC[?25l`) sequence is followed later by SHOW_CURSOR (`ESC[?25h`). */
export function cursorRestoredInTranscript(transcript) {
  const lastHide = transcript.lastIndexOf('\u001b[?25l')
  if (lastHide === -1) return true
  const lastShow = transcript.lastIndexOf('\u001b[?25h')
  return lastShow > lastHide
}

const SET_SCROLL_REGION = new RegExp(`${String.fromCharCode(27)}\\[\\d+;\\d+r`, 'g')
const lastRegionSet = (text) => Math.max(-1, ...[...text.matchAll(SET_SCROLL_REGION)].map((match) => match.index ?? -1))

/** Whether every scroll region the CLI set is reset and every pushed tab title is popped before exit. */
export function terminalRestoredInTranscript(transcript) {
  const lastSet = lastRegionSet(transcript)
  const lastReset = transcript.lastIndexOf('\u001b[r')
  const pushes = transcript.split('\u001b[22;0t').length - 1
  const pops = transcript.split('\u001b[23;0t').length - 1
  if (lastSet > lastReset) return { ok: false, detail: 'A scroll region was still set when the CLI exited' }
  if (pushes > pops) return { ok: false, detail: `Tab title pushed ${pushes} time(s) but restored ${pops} time(s)` }
  return {
    ok: true,
    detail: lastSet === -1 ? 'No scroll region or tab title was left changed' : 'Scroll region reset and tab title restored before exit',
  }
}

/** Injects a synthetic fault into an observation for known-bad control verification. */
export function applyControl(obs, control) {
  if (!control || CONTROLS[control].scenario !== obs.scenario) return obs
  switch (control) {
    case 'missing-artifact':
      return {
        ...obs,
        control,
        sideEffects: {
          ...obs.sideEffects,
          reportJson: null,
          reportHtmlPresent: false,
          packPresent: false,
        },
      }
    case 'empty-screen':
      return { ...obs, control, screenText: '' }
    case 'dry-run-wrote-files':
      return {
        ...obs,
        control,
        sideEffects: {
          ...obs.sideEffects,
          outDirEntries: ['report.json'],
        },
      }
    case 'wrong-exit-code':
      return { ...obs, control, exitCode: 0 }
    case 'ansi-in-json':
      return {
        ...obs,
        control,
        screenText: `\u001b[31m${obs.screenText}\u001b[0m`,
        rawTranscript: `\u001b[31m${obs.rawTranscript}\u001b[0m`,
      }
    case 'cursor-hidden':
      return {
        ...obs,
        control,
        rawTranscript: `${obs.rawTranscript.replaceAll('\u001b[?25h', '')}\u001b[?25l`,
      }
    default:
      return obs
  }
}

/** Evaluates screen text, raw ANSI transcript, exit code, and filesystem side effects for one scenario. */
export function evaluateScenario(obs) {
  const def = SCENARIOS[obs.scenario]
  const text = obs.screenText ?? ''
  const sideEffects = obs.sideEffects ?? {}
  const checks = [
    {
      id: 'exit-code',
      ok: obs.exitCode === def.expectedExit && (obs.stepErrors ?? []).length === 0,
      detail:
        (obs.stepErrors ?? []).length > 0
          ? obs.stepErrors.join('; ')
          : `exit ${String(obs.exitCode)} (expected ${String(def.expectedExit)})`,
    },
  ]

  if (obs.mode === 'pty') {
    const restored = cursorRestoredInTranscript(obs.rawTranscript ?? '')
    checks.push({
      id: 'cursor-restored',
      ok: restored,
      detail: restored ? 'Terminal cursor visibility restored before exit' : 'HIDE_CURSOR emitted without a trailing SHOW_CURSOR',
    })
    checks.push({ id: 'terminal-restored', ...terminalRestoredInTranscript(obs.rawTranscript ?? '') })
  }

  if (obs.scenario === 'showcase-run') {
    const tableMarkers = [
      'rsim rsim-showcase',
      'VARIANT',
      'SCORED',
      'PASS',
      'DIRECTION',
      'COST',
      'Baseline',
      'Policy Checked',
      '0.0%',
      '100.0%',
      '2/0/0',
      'NO REGRESSION',
    ]
    const missing = tableMarkers.filter((marker) => !text.includes(marker))
    checks.push({
      id: 'comparison-table',
      ok: missing.length === 0,
      detail:
        missing.length === 0
          ? 'Rendered full showcase comparison table with Baseline and Policy Checked rows'
          : `Missing terminal markers: ${missing.join(', ')}`,
    })
    const hasScopeAndRelease =
      text.includes('scope: 4 of 4 episodes ran end to end') && text.includes('release decision: not requested')
    checks.push({
      id: 'release-and-scope',
      ok: hasScopeAndRelease,
      detail: hasScopeAndRelease
        ? 'Rendered end-to-end scope and not-requested release line'
        : 'Missing end-to-end scope or release decision line',
    })
    const report = sideEffects.reportJson
    const artifactsOk =
      Boolean(report) &&
      report.spec_name === 'rsim-showcase' &&
      report.completed_episodes === 4 &&
      sideEffects.episodeCount === 4 &&
      sideEffects.reportHtmlPresent === true &&
      sideEffects.packPresent === true
    checks.push({
      id: 'artifacts-written',
      ok: artifactsOk,
      detail: artifactsOk
        ? 'Persisted report.json (4 episodes), episodes.jsonl, report.html, and policy_checked simpack'
        : 'Missing or incomplete persisted run artifacts in scratch --out-dir',
    })
  } else if (obs.scenario === 'narrow-run') {
    const narrowMarkers = ['rsim-showcase', 'Baseline', 'Policy Checked', 'NO REGRESSION', 'release decision: not requested']
    const missing = narrowMarkers.filter((marker) => !text.includes(marker))
    checks.push({
      id: 'narrow-output',
      ok: missing.length === 0,
      detail:
        missing.length === 0
          ? 'Narrow 80-col terminal rendered showcase arms, verdict, and release line'
          : `Missing narrow-terminal markers: ${missing.join(', ')}`,
    })
    const report = sideEffects.reportJson
    const artifactsOk = Boolean(report) && report.completed_episodes === 4 && sideEffects.episodeCount === 4
    checks.push({
      id: 'artifacts-written',
      ok: artifactsOk,
      detail: artifactsOk ? 'Persisted report.json and 4 episodes in scratch --out-dir' : 'Missing report.json or episodes.jsonl',
    })
  } else if (obs.scenario === 'run-plan') {
    const planMarkers = [
      'Execution plan (no calls):',
      '4 episodes before stopping rules',
      'baseline',
      'policy_checked',
      'configured budgets:',
    ]
    const missing = planMarkers.filter((marker) => !text.includes(marker))
    checks.push({
      id: 'plan-summary',
      ok: missing.length === 0,
      detail:
        missing.length === 0
          ? 'Rendered dry-run execution plan counts, variants, and budgets'
          : `Missing plan markers: ${missing.join(', ')}`,
    })
    const entries = Array.isArray(sideEffects.outDirEntries) ? sideEffects.outDirEntries : []
    checks.push({
      id: 'dry-run-no-files',
      ok: entries.length === 0,
      detail:
        entries.length === 0
          ? 'Dry-run wrote zero files into scratch --out-dir'
          : `Dry-run unexpectedly created files: ${entries.join(', ')}`,
    })
  } else if (obs.scenario === 'saved-diff') {
    const diffMarkers = [
      'diff baseline',
      'vs policy_checked',
      '0.0% -> 100.0%',
      'W/L/T=2/0/0',
      'insufficient evidence',
      'release decision: abstained',
      'trials only the candidate passed:',
    ]
    const missing = diffMarkers.filter((marker) => !text.includes(marker))
    checks.push({
      id: 'diff-summary',
      ok: missing.length === 0,
      detail:
        missing.length === 0
          ? 'Rendered paired diff delta, insufficient evidence, abstained release, and improved trials'
          : `Missing diff markers: ${missing.join(', ')}`,
    })
  } else if (obs.scenario === 'diagnose-pack') {
    const boxMarkers = [
      'diagnose ',
      'variant=policy_checked',
      'scenario=eligible_refund',
      'context boxes:',
      'system',
      'tool_schemas',
      'user_messages',
      'assistant_messages',
      'tool_outputs',
    ]
    const missing = boxMarkers.filter((marker) => !text.includes(marker))
    checks.push({
      id: 'diagnose-boxes',
      ok: missing.length === 0,
      detail:
        missing.length === 0
          ? 'Rendered simpack header and all five context token boxes'
          : `Missing diagnose markers: ${missing.join(', ')}`,
    })
    const hasLint = text.includes('kv-cache prefix lint')
    checks.push({
      id: 'prefix-lint',
      ok: hasLint,
      detail: hasLint ? 'Rendered kv-cache prefix lint section' : 'Missing kv-cache prefix lint output',
    })
  } else if (obs.scenario === 'headless-json') {
    const raw = obs.rawTranscript ?? ''
    const hasAnsi = raw.includes('\u001b[') || raw.includes('\u001b]') || (obs.stderr ?? '').includes('\u001b')
    let parsed = null
    let parseError = ''
    if (!hasAnsi) {
      try {
        parsed = JSON.parse(raw)
      } catch (error) {
        parseError = error instanceof Error ? error.message : String(error)
      }
    }
    const jsonOk =
      !hasAnsi &&
      Boolean(parsed) &&
      parsed.spec_name === 'rsim-showcase' &&
      parsed.completed_episodes === 4 &&
      Array.isArray(parsed.variants) &&
      parsed.variants.length === 2
    checks.push({
      id: 'clean-json',
      ok: jsonOk,
      detail: hasAnsi
        ? 'ANSI escape sequence leaked into --json output'
        : jsonOk
          ? 'Piped stdout is valid RunReport JSON (4 episodes, 2 variants) with zero ANSI escapes'
          : `Invalid or incomplete RunReport JSON${parseError ? `: ${parseError}` : ''}`,
    })
    const disk = sideEffects.reportJson
    const matchesDisk =
      Boolean(parsed && disk) &&
      parsed.run_id === disk.run_id &&
      parsed.completed_episodes === disk.completed_episodes
    checks.push({
      id: 'artifacts-match-stdout',
      ok: matchesDisk,
      detail: matchesDisk
        ? 'Persisted report.json matches piped JSON run_id and completed_episodes'
        : 'Persisted report.json missing or mismatched with stdout JSON',
    })
  }

  return checks
}

/** Chooses `gh pr comment --attach` on gh >= 2.99 or `refs/evidence/pr-N` fallback on older gh. */
export function chooseUploadMode(requested, ghVersionOutput) {
  if (requested === 'attach') return { mode: 'attach', reason: 'forced --upload attach' }
  if (requested === 'ref') return { mode: 'ref', reason: 'forced --upload ref' }
  const match = /gh version (\d+)\.(\d+)/.exec(ghVersionOutput)
  const supportsAttach = Boolean(match && (Number(match[1]) > 2 || (Number(match[1]) === 2 && Number(match[2]) >= 99)))
  return supportsAttach
    ? { mode: 'attach', reason: `gh ${match[1]}.${match[2]} supports --attach` }
    : { mode: 'ref', reason: 'gh < 2.99 or unavailable; using refs/evidence/pr-N' }
}

/** Moves `gh pr comment --attach` appended video URLs back into their inline positions above the footer. */
export function inlineAppendedVideos(body, footer = EVIDENCE_FOOTER) {
  const [head, tail] = body.split(footer)
  if (head === undefined || tail === undefined) return null
  const urls = tail.match(/https:\/\/github\.com\/user-attachments\/assets\/[0-9a-f-]+/g) ?? []
  const refs = head.match(/^\.\/[\w.-]+\.(mp4|webm|mov)$/gm) ?? []
  if (refs.length === 0 || refs.length !== urls.length) return null
  let rewritten = head
  refs.forEach((ref, index) => {
    rewritten = rewritten.replace(ref, urls[index])
  })
  return `${rewritten}${footer}\n`
}

/** Builds `gh pr comment` arguments with `--attach` flags for screenshots and videos. */
export function ghCommentArgs(repo, prNumber, bodyFile, attachments) {
  const args = ['pr', 'comment', String(prNumber), '--repo', repo, '--body-file', bodyFile]
  for (const { file, alt } of attachments) {
    args.push('--attach', /\.(mp4|webm|mov)$/.test(file) ? `./${file}` : `./${file}#${alt}`)
  }
  return args
}

/** Builds a PR comment pairing `before` vs `after` terminal screenshots/videos with the verification block. */
export function buildEvidenceComment(manifests, intendedChange, options = {}) {
  if (manifests.length === 0) throw new Error('at least one manifest is required')
  const source = options.imageSource ?? ((file) => `./${file}`)
  const attachments = []
  const warnings = []
  const latest = manifests.at(-1)
  const before = manifests.find((item) => item.label === 'before')
  const after = manifests.find((item) => item.label === 'after')

  const lines = [
    '## rsim CLI terminal preview',
    '',
    intendedChange ? `**Intended change:** ${intendedChange}` : '**Intended change:** not stated.',
    '',
  ]

  const allScenarios = [...new Set(manifests.flatMap((manifest) => manifest.scenarios.map((run) => run.scenario)))]
  const allPassed = manifests.every((manifest) => manifest.scenarios.every((run) => run.passed))
  if (!FULL_SHA.test(latest.gitSha)) {
    warnings.push(`No verification block: sha "${latest.gitSha}" is not a full commit id`)
  } else {
    const httpsImages = manifests
      .flatMap((manifest) => manifest.files.filter((file) => file.kind === 'screenshot').map((file) => source(file.file)))
      .filter((url) => url.startsWith('https://'))
    lines.push(
      renderVerificationBlock(
        {
          skill: 'verify-rsim-cli',
          journey: allScenarios.join('+'),
          result: allPassed ? 'pass' : 'fail',
          sha: latest.gitSha,
          base: latest.gitBase || before?.gitSha || options.fallbackBase || '',
          dirty: manifests.some((manifest) => manifest.dirty),
          evidence: httpsImages,
        },
        { warn: (message) => warnings.push(message) }
      ),
      ''
    )
  }

  if (manifests.length === 2 && before && after) {
    lines.push(
      `Comparing \`before\` (\`${before.gitSha.slice(0, 10)}\`) vs \`after\` (\`${after.gitSha.slice(0, 10)}\`) in \`wterm\` (real PTY, 24-bit truecolor, offline synthetic fixtures).`,
      ''
    )
    for (const scenarioId of allScenarios) {
      const def = SCENARIOS[scenarioId]
      const beforeRun = before.scenarios.find((run) => run.scenario === scenarioId)
      const afterRun = after.scenarios.find((run) => run.scenario === scenarioId)
      lines.push(`### ${def?.title ?? scenarioId} (\`${scenarioId}\`)`, '')
      const beforeShots = before.files.filter((file) => file.scenario === scenarioId && file.kind === 'screenshot')
      const afterShots = after.files.filter((file) => file.scenario === scenarioId && file.kind === 'screenshot')
      const stepOrder = [...new Set([...beforeShots.map((s) => s.step), ...afterShots.map((s) => s.step)])]
      if (stepOrder.length > 0) {
        lines.push(`| Step | Before (\`${before.gitSha.slice(0, 10)}\`) | After (\`${after.gitSha.slice(0, 10)}\`) |`, '| --- | --- | --- |')
        for (const step of stepOrder) {
          const b = beforeShots.find((item) => item.step === step)
          const a = afterShots.find((item) => item.step === step)
          let bCell = '_—_'
          let aCell = '_—_'
          if (b) {
            const alt = `before ${scenarioId} ${step}`
            attachments.push({ file: b.file, alt })
            bCell = `![${alt}](${source(b.file)})`
          }
          if (a) {
            const alt = `after ${scenarioId} ${step}`
            attachments.push({ file: a.file, alt })
            aCell = `![${alt}](${source(a.file)})`
          }
          lines.push(`| ${a?.caption ?? b?.caption ?? step} | ${bCell} | ${aCell} |`)
        }
        lines.push('')
      }
      const beforeVideo = before.files.find((file) => file.scenario === scenarioId && file.kind === 'video')
      const afterVideo = after.files.find((file) => file.scenario === scenarioId && file.kind === 'video')
      if (beforeVideo) {
        attachments.push({ file: beforeVideo.file, alt: `before ${scenarioId} video` })
        lines.push(`**Before walkthrough (\`${before.gitSha.slice(0, 10)}\`):**`, '', source(beforeVideo.file), '')
      }
      if (afterVideo) {
        attachments.push({ file: afterVideo.file, alt: `after ${scenarioId} video` })
        lines.push(`**After walkthrough (\`${after.gitSha.slice(0, 10)}\`):**`, '', source(afterVideo.file), '')
      }
      if (beforeRun || afterRun) {
        lines.push('<details><summary>Assertions</summary>', '')
        if (beforeRun) {
          lines.push(`**Before (\`${before.gitSha.slice(0, 10)}\`)** — ${beforeRun.passed ? 'passed' : 'FAILED'}`)
          for (const check of beforeRun.assertions) lines.push(`- ${check.ok ? '✅' : '❌'} \`${check.id}\`: ${check.detail}`)
          lines.push('')
        }
        if (afterRun) {
          lines.push(`**After (\`${after.gitSha.slice(0, 10)}\`)** — ${afterRun.passed ? 'passed' : 'FAILED'}`)
          for (const check of afterRun.assertions) lines.push(`- ${check.ok ? '✅' : '❌'} \`${check.id}\`: ${check.detail}`)
          lines.push('')
        }
        lines.push('</details>', '')
      }
    }
  } else {
    for (const manifest of manifests) {
      lines.push(
        `### \`${manifest.label}\` (\`${manifest.gitSha.slice(0, 10)}\`${manifest.dirty ? ' dirty' : ''} on \`${manifest.gitBranch}\`)`,
        ''
      )
      for (const run of manifest.scenarios) {
        lines.push(`**${SCENARIOS[run.scenario]?.title ?? run.scenario}** (\`${run.scenario}\`) — ${run.passed ? 'passed' : 'FAILED'}`, '')
        for (const check of run.assertions) lines.push(`- ${check.ok ? '✅' : '❌'} \`${check.id}\`: ${check.detail}`)
        lines.push('')
        for (const entry of manifest.files.filter((file) => file.scenario === run.scenario)) {
          const alt = `${manifest.label} ${entry.scenario} ${entry.step}`
          attachments.push({ file: entry.file, alt })
          lines.push(entry.kind === 'video' ? source(entry.file) : `![${alt}](${source(entry.file)})`, '')
        }
      }
    }
  }

  if (options.uploadMode !== 'ref' && attachments.length > GH_ATTACH_MAX_FILES) {
    throw new Error(`gh pr comment accepts at most ${GH_ATTACH_MAX_FILES} attachments; this evidence has ${attachments.length}.`)
  }

  lines.push(
    '<details><summary>Manifests</summary>',
    '',
    '```json',
    JSON.stringify(manifests, null, 2),
    '```',
    '',
    '</details>',
    '',
    EVIDENCE_FOOTER
  )

  return { body: `${lines.join('\n')}\n`, attachments, warnings }
}
