export const VERIFICATION_MARKER = '<!-- rsim-verification v1 -->'
export const FULL_SHA = /^[0-9a-f]{40}$/

const UNKNOWN = 'unknown'
const SEPARATOR = ' · '

function singleLine(value, name) {
  const text = String(value ?? '')
  if (text.trim().length === 0) throw new Error(`verification ${name} is required`)
  if (/[\r\n]/.test(text)) throw new Error(`verification ${name} must be one line`)
  if (text.includes(SEPARATOR)) throw new Error(`verification ${name} must not contain "${SEPARATOR}"`)
  return text
}

/** Validates commit provenance: requires a full 40-char HEAD sha; degrades unknown base/dirty with warnings. */
export function resolveVerificationProvenance({ sha, base, dirty }) {
  if (!FULL_SHA.test(String(sha))) {
    throw new Error(`verification sha must be a full 40-character commit id, got "${String(sha)}"`)
  }
  const resolved = {
    sha,
    base: FULL_SHA.test(String(base)) ? base : UNKNOWN,
    dirty: typeof dirty === 'boolean' ? dirty : UNKNOWN,
  }
  const warnings = []
  if (resolved.base === UNKNOWN) {
    warnings.push(`verification base "${String(base ?? '')}" is not a full commit id; rendered as unknown (run git fetch origin main)`)
  }
  if (resolved.dirty === UNKNOWN) warnings.push('verification dirty flag is unknown; rendered as unknown')
  return { ...resolved, warnings }
}

function evidenceList(evidence) {
  const items = (Array.isArray(evidence) ? evidence : [evidence]).filter(
    (item) => typeof item === 'string' && item.trim().length > 0
  )
  for (const item of items) {
    if (/[\r\n]/.test(item)) throw new Error('verification evidence entries must be one line')
  }
  return items.map((item) => item.trim().replace(/[ \t]/g, (char) => (char === ' ' ? '%20' : '%09')))
}

/** Renders the five-line `<!-- rsim-verification v1 -->` summary block for PR descriptions and comments. */
export function renderVerificationBlock(input, { warn = (message) => console.warn(message) } = {}) {
  if (input.result !== 'pass' && input.result !== 'fail') {
    throw new Error(`verification result must be pass or fail, got "${String(input.result)}"`)
  }
  const skill = singleLine(input.skill, 'skill')
  const journey = singleLine(input.journey, 'journey')
  const provenance = resolveVerificationProvenance(input)
  for (const message of provenance.warnings) warn(message)
  const links = evidenceList(input.evidence)
  return [
    VERIFICATION_MARKER,
    '## Verification',
    `- skill: ${skill}${SEPARATOR}journey: ${journey}${SEPARATOR}result: ${input.result}`,
    `- sha: ${provenance.sha}${SEPARATOR}base: ${provenance.base}${SEPARATOR}dirty: ${provenance.dirty}`,
    `- evidence: ${links.length > 0 ? links.join(' ') : 'none'}`,
  ].join('\n')
}

const BLOCK_LINES = [
  /^## Verification$/,
  /^- skill: (?<skill>.+?) · journey: (?<journey>.+?) · result: (?<result>pass|fail)$/,
  /^- sha: (?<sha>[0-9a-f]{40}) · base: (?<base>[0-9a-f]{40}|unknown) · dirty: (?<dirty>true|false|unknown)$/,
  /^- evidence: (?<evidence>.+)$/,
]

/** Parses the first verification block in markdown text; returns null when absent. */
export function parseVerificationBlock(text) {
  const lines = String(text ?? '').split(/\r?\n/)
  const at = lines.findIndex((line) => line.trim() === VERIFICATION_MARKER)
  if (at === -1) return null
  const groups = {}
  BLOCK_LINES.forEach((pattern, index) => {
    const line = lines[at + 1 + index] ?? ''
    const match = pattern.exec(line)
    if (!match) throw new Error(`malformed verification block at line ${index + 2}: "${line}"`)
    Object.assign(groups, match.groups)
  })
  return {
    skill: groups.skill,
    journey: groups.journey,
    result: groups.result,
    sha: groups.sha,
    base: groups.base,
    dirty: groups.dirty === UNKNOWN ? UNKNOWN : groups.dirty === 'true',
    evidence: groups.evidence === 'none' ? [] : groups.evidence.split(' '),
  }
}

/** Updates a posted comment's evidence line with the uploaded https image URLs written by `gh pr comment --attach`. */
export function fillVerificationEvidence(body) {
  const text = String(body ?? '')
  if (!text.includes(VERIFICATION_MARKER)) return null
  const urls = [...new Set([...text.matchAll(/!\[[^\]]*\]\((https:\/\/[^)\s]+)\)/g)].map((match) => match[1]))]
  const filled = text.replace(/^- evidence: .*$/m, `- evidence: ${urls.length > 0 ? urls.join(' ') : 'none'}`)
  return filled === text ? null : filled
}
