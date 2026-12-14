import assert from 'node:assert/strict'
import test from 'node:test'
import { evidenceBlobUrl, evidenceRefName, evidenceRepoPath, evidenceTreeEntries, uploadEvidenceToRef } from './evidence-ref.mjs'
import {
  CONTROLS,
  EVIDENCE_FOOTER,
  SCENARIOS,
  applyControl,
  buildEvidenceComment,
  chooseUploadMode,
  cursorRestoredInTranscript,
  evaluateScenario,
  ghCommentArgs,
  inlineAppendedVideos,
  terminalRestoredInTranscript,
} from './pure.mjs'
import {
  VERIFICATION_MARKER,
  fillVerificationEvidence,
  parseVerificationBlock,
  renderVerificationBlock,
} from './verification-block.mjs'

const SHA_A = 'a'.repeat(40)
const SHA_B = 'b'.repeat(40)

function validObservation(scenario) {
  if (scenario === 'showcase-run') {
    return {
      scenario,
      mode: 'pty',
      exitCode: 0,
      screenText: [
        'rsim rsim-showcase (run_1234567890) │ 4 episodes (0 cached, 0 pruned) │ 0.02s │ $0.0279',
        '  VARIANT                  SCORED   UNSCORED      PASS    PASS^2        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST',
        '  Baseline                    2/2     0 (0%)      0.0%      0.0%                          —          —       BASELINE  $0.0121',
        '  Policy Checked              2/2     0 (0%)    100.0%    100.0%           +100% [no range]      2/0/0  NO REGRESSION  $0.0158',
        '  scope: 4 of 4 episodes ran end to end',
        '  release decision: not requested',
      ].join('\n'),
      rawTranscript: 'rsim rsim-showcase',
      stderr: '',
      sideEffects: {
        reportJson: { spec_name: 'rsim-showcase', run_id: 'run_1234567890', completed_episodes: 4 },
        episodeCount: 4,
        reportHtmlPresent: true,
        packPresent: true,
      },
      stepErrors: [],
    }
  }
  if (scenario === 'narrow-run') {
    return {
      scenario,
      mode: 'pty',
      exitCode: 0,
      screenText: 'rsim rsim-showcase\nBaseline 0.0%\nPolicy Checked 100.0% NO REGRESSION\nrelease decision: not requested',
      rawTranscript: 'rsim rsim-showcase',
      stderr: '',
      sideEffects: {
        reportJson: { spec_name: 'rsim-showcase', completed_episodes: 4 },
        episodeCount: 4,
      },
      stepErrors: [],
    }
  }
  if (scenario === 'run-plan') {
    return {
      scenario,
      mode: 'pty',
      exitCode: 0,
      screenText: [
        'Execution plan (no calls): 1 scenarios in 1 clusters × 2 variants × 2 trials',
        '  4 episodes before stopping rules: 0 local cache matches, 4 fresh',
        '  baseline (baseline): 0 cached, 2 fresh',
        '  policy_checked (system prompt): 0 cached, 2 fresh',
        '  configured budgets: $25 total, $2 per episode (not a spend estimate)',
      ].join('\n'),
      rawTranscript: 'Execution plan (no calls):',
      stderr: '',
      sideEffects: { outDirEntries: [] },
      stepErrors: [],
    }
  }
  if (scenario === 'saved-diff') {
    return {
      scenario,
      mode: 'pty',
      exitCode: 3,
      screenText: [
        'diff baseline (/tmp/run) vs policy_checked (/tmp/run):',
        '  0.0% -> 100.0% (delta +100.0%, pairs=2, W/L/T=2/0/0)',
        '  insufficient evidence │ needs better than the baseline',
        '      release decision: abstained',
        '  trials only the candidate passed: eligible_refund#0, eligible_refund#1',
      ].join('\n'),
      rawTranscript: 'diff baseline',
      stderr: '',
      sideEffects: {},
      stepErrors: [],
    }
  }
  if (scenario === 'diagnose-pack') {
    return {
      scenario,
      mode: 'pty',
      exitCode: 0,
      screenText: [
        'diagnose ep_123 (variant=policy_checked scenario=eligible_refund model=mock turns=1): ~312 est. tokens',
        '  context boxes:',
        '    system 20 tok',
        '    tool_schemas 111 tok',
        '    user_messages 15 tok',
        '    assistant_messages 107 tok',
        '    tool_outputs 61 tok',
        '  kv-cache prefix lint (1 finding(s)):',
      ].join('\n'),
      rawTranscript: 'diagnose ep_123',
      stderr: '',
      sideEffects: {},
      stepErrors: [],
    }
  }
  const report = {
    spec_name: 'rsim-showcase',
    run_id: 'run_1234567890',
    completed_episodes: 4,
    variants: [
      { variant_id: 'baseline', total_cost_usd: 0.0121 },
      { variant_id: 'policy_checked', total_cost_usd: 0.0158 },
    ],
  }
  const json = JSON.stringify(report)
  return {
    scenario: 'headless-json',
    mode: 'headless',
    exitCode: 0,
    screenText: json,
    rawTranscript: json,
    stderr: '',
    sideEffects: { reportJson: report },
    stepErrors: [],
  }
}

test('every mapped scenario passes on valid observations', () => {
  for (const scenario of Object.keys(SCENARIOS)) {
    const checks = evaluateScenario(validObservation(scenario))
    assert.ok(
      checks.every((check) => check.ok),
      `Expected ${scenario} to pass, failed: ${checks.filter((c) => !c.ok).map((c) => `${c.id}: ${c.detail}`).join('; ')}`
    )
  }
})

test('headless report agreement rejects differing nested fields and array order', () => {
  const modified = validObservation('headless-json')
  modified.sideEffects.reportJson.variants[0].total_cost_usd = 0.05

  const reordered = validObservation('headless-json')
  reordered.sideEffects.reportJson.variants.reverse()

  for (const obs of [modified, reordered]) {
    const checks = evaluateScenario(obs)
    assert.equal(checks.find(({ id }) => id === 'clean-json').ok, true)
    assert.equal(checks.find(({ id }) => id === 'artifacts-match-stdout').ok, false)
  }
})

test('headless report agreement ignores JSON whitespace and object key order', () => {
  const obs = validObservation('headless-json')
  const report = obs.sideEffects.reportJson
  obs.rawTranscript = JSON.stringify(Object.fromEntries(Object.entries(report).reverse()), null, 2) + '\n'
  report.variants[0] = Object.fromEntries(Object.entries(report.variants[0]).reverse())

  assert.equal(evaluateScenario(obs).find(({ id }) => id === 'artifacts-match-stdout').ok, true)
})

test('every known-bad control fails its targeted assertion', () => {
  const expectedFailedId = {
    'missing-artifact': 'artifacts-written',
    'empty-screen': 'narrow-output',
    'dry-run-wrote-files': 'dry-run-no-files',
    'wrong-exit-code': 'exit-code',
    'ansi-in-json': 'clean-json',
    'cursor-hidden': 'cursor-restored',
  }
  for (const [controlId, def] of Object.entries(CONTROLS)) {
    const mutated = applyControl(validObservation(def.scenario), controlId)
    const checks = evaluateScenario(mutated)
    const failed = checks.filter((check) => !check.ok).map((check) => check.id)
    assert.ok(
      failed.includes(expectedFailedId[controlId]),
      `Control ${controlId} should fail ${expectedFailedId[controlId]}, got: ${failed.join(', ') || 'none'}`
    )
  }
})

test('cursor and terminal restoration helpers catch leaked escape sequences', () => {
  assert.equal(cursorRestoredInTranscript('plain output'), true)
  assert.equal(cursorRestoredInTranscript('\u001b[?25lwork\u001b[?25h'), true)
  assert.equal(cursorRestoredInTranscript('\u001b[?25lwork'), false)

  assert.equal(terminalRestoredInTranscript('plain').ok, true)
  assert.equal(terminalRestoredInTranscript('\u001b[4;20rwork\u001b[r').ok, true)
  assert.equal(terminalRestoredInTranscript('\u001b[4;20rwork').ok, false)
  assert.equal(terminalRestoredInTranscript('\u001b[22;0twork').ok, false)
  assert.equal(terminalRestoredInTranscript('\u001b[22;0twork\u001b[23;0t').ok, true)
})

test('verification block renders, parses, and fills uploaded image URLs', () => {
  const warnings = []
  const block = renderVerificationBlock(
    {
      skill: 'verify-rsim-cli',
      journey: 'showcase-run+saved-diff',
      result: 'pass',
      sha: SHA_B,
      base: SHA_A,
      dirty: false,
    },
    { warn: (msg) => warnings.push(msg) }
  )
  assert.equal(warnings.length, 0)
  assert.ok(block.startsWith(VERIFICATION_MARKER))

  const parsed = parseVerificationBlock(block)
  assert.deepEqual(parsed, {
    skill: 'verify-rsim-cli',
    journey: 'showcase-run+saved-diff',
    result: 'pass',
    sha: SHA_B,
    base: SHA_A,
    dirty: false,
    evidence: [],
  })

  const comment = `${block}\n\n![after showcase](https://github.com/user-attachments/assets/1111)\n`
  const filled = fillVerificationEvidence(comment)
  assert.ok(filled?.includes('- evidence: https://github.com/user-attachments/assets/1111'))

  assert.throws(() =>
    renderVerificationBlock({ skill: 'verify-rsim-cli', journey: 'a', result: 'pass', sha: 'short' })
  )
})

test('upload mode selection and gh attach helpers', () => {
  assert.equal(chooseUploadMode('auto', 'gh version 2.103.3 (2026-10-26)').mode, 'attach')
  assert.equal(chooseUploadMode('auto', 'gh version 2.80.0').mode, 'ref')
  assert.equal(chooseUploadMode('ref', 'gh version 2.103.3').mode, 'ref')

  const args = ghCommentArgs('owner/rsim', 42, 'comment.md', [
    { file: 'after-showcase-run-result.png', alt: 'after showcase' },
    { file: 'after-showcase-run.mp4', alt: 'after showcase video' },
  ])
  assert.deepEqual(args, [
    'pr',
    'comment',
    '42',
    '--repo',
    'owner/rsim',
    '--body-file',
    'comment.md',
    '--attach',
    './after-showcase-run-result.png#after showcase',
    '--attach',
    './after-showcase-run.mp4',
  ])

  const body = `Intro\n\n./after-showcase-run.mp4\n\n${EVIDENCE_FOOTER}\n\nhttps://github.com/user-attachments/assets/abc-123\n`
  const inlined = inlineAppendedVideos(body)
  assert.ok(inlined?.includes('https://github.com/user-attachments/assets/abc-123\n\n' + EVIDENCE_FOOTER))
})

test('before/after PR comment pairs screenshots, walkthrough videos, and enforces attachment cap', () => {
  const mkManifest = (label, sha) => ({
    label,
    gitSha: sha,
    gitBase: SHA_A,
    gitBranch: label === 'before' ? 'main' : 'feat/test',
    dirty: false,
    binaryFresh: true,
    binarySha256: '0'.repeat(64),
    binaryPath: `/repo/target/debug/rsim`,
    capturedAt: '2026-12-13T00:00:00.000Z',
    scenarios: [
      {
        scenario: 'showcase-run',
        passed: true,
        exitCode: 0,
        assertions: [{ id: 'exit-code', ok: true, detail: 'exit 0 (expected 0)' }],
      },
    ],
    files: [
      {
        file: `${label}-showcase-run-result.png`,
        kind: 'screenshot',
        scenario: 'showcase-run',
        step: 'result',
        caption: 'Showcase comparison table',
      },
      {
        file: `${label}-showcase-run.mp4`,
        kind: 'video',
        scenario: 'showcase-run',
        step: 'walkthrough',
        caption: 'Showcase comparison table walkthrough',
      },
    ],
  })

  const built = buildEvidenceComment([mkManifest('before', SHA_A), mkManifest('after', SHA_B)], 'Preview table spacing')
  assert.equal(built.warnings.length, 0)
  assert.equal(built.attachments.length, 4)
  assert.ok(built.body.includes('| Step | Before (`aaaaaaaaaa`) | After (`bbbbbbbbbb`) |'))
  assert.ok(built.body.includes('![before showcase-run result](./before-showcase-run-result.png)'))
  assert.ok(built.body.includes('![after showcase-run result](./after-showcase-run-result.png)'))
  assert.ok(built.body.includes('./after-showcase-run.mp4'))
  assert.ok(built.body.includes(VERIFICATION_MARKER))
})

test('evidence-ref helper creates ref commit and returns blob URLs', () => {
  assert.equal(evidenceRefName(7), 'refs/evidence/pr-7')
  assert.equal(evidenceRepoPath({ gitSha: SHA_A, file: 'a.png' }), `${SHA_A}/a.png`)
  assert.equal(
    evidenceBlobUrl({ repo: 'owner/rsim', commitSha: SHA_B, path: `${SHA_A}/a.png` }),
    `https://github.com/owner/rsim/blob/${SHA_B}/${SHA_A}/a.png?raw=true`
  )
  assert.deepEqual(evidenceTreeEntries([{ path: 'x.png', sha: '123' }]), [
    { path: 'x.png', mode: '100644', type: 'blob', sha: '123' },
  ])

  const calls = []
  const uploaded = uploadEvidenceToRef({
    repo: 'owner/rsim',
    prNumber: 7,
    gitSha: SHA_A,
    evidenceDir: '/tmp/unused',
    files: ['shot.png'],
    readFile: () => Buffer.from('png-bytes'),
    sleep: () => undefined,
    api: (method, endpoint, body) => {
      calls.push(`${method} ${endpoint}`)
      if (endpoint === 'git/blobs') return { ok: true, data: { sha: 'blob1' } }
      if (endpoint === 'git/ref/evidence/pr-7') return { ok: false, status: '404', stderr: 'Not Found' }
      if (endpoint === 'git/trees') {
        assert.equal(body.tree[0].path, `${SHA_A}/shot.png`)
        return { ok: true, data: { sha: 'tree1' } }
      }
      if (endpoint === 'git/commits') return { ok: true, data: { sha: SHA_B } }
      if (endpoint === 'git/refs') return { ok: true, data: { ref: 'refs/evidence/pr-7' } }
      throw new Error(`unexpected ${method} ${endpoint}`)
    },
  })
  assert.equal(uploaded.ref, 'refs/evidence/pr-7')
  assert.equal(uploaded.commitSha, SHA_B)
  assert.equal(
    uploaded.urls.get('shot.png'),
    `https://github.com/owner/rsim/blob/${SHA_B}/${SHA_A}/shot.png?raw=true`
  )
  assert.equal(calls.length, 5)
})
