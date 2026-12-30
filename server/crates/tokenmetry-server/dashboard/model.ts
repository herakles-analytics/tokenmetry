const DAY_MS = 86_400_000
export const ATTOS_PER_MICRO = 1_000_000_000_000n

export type Period = { from: string; through: string; days: number }
export type Totals = {
  events: number
  inputTokens: number
  outputTokens: number
  cacheReadTokens: number
  cacheWriteTokens: number
  reasoningTokens: number
  reportedCostUsdMicros: bigint | null
  estimatedCostUsdAttos: bigint | null
  eventsWithoutPrice: number
}
export type UsageRow = Totals & {
  day: string
  projectId: string | null
  source: string
  model: string
}
export type Report = { installationId: string; rows: UsageRow[]; projects: Map<string, string> }
export type Sessions = { sessions: number; countedFrom: string | null }
export type Filters = {
  project: { kind: "all" } | { kind: "unallocated" } | { kind: "project"; id: string }
  source: string | null
  day: string | null
}

const dayString = (instant: number) => new Date(instant).toISOString().slice(0, 10)

function dayMillis(day: string): number | undefined {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(day)) return undefined
  const instant = Date.parse(day)
  return Number.isFinite(instant) && dayString(instant) === day ? instant : undefined
}

export function customPeriod(from: string, through: string): Period | undefined {
  const start = dayMillis(from)
  const end = dayMillis(through)
  if (start === undefined || end === undefined || from > through || through === "9999-12-31") return undefined
  const days = (end - start) / DAY_MS + 1
  return days <= 366 ? { from, through, days } : undefined
}

export function rollingPeriod(days: 7 | 30 | 90, now = new Date()): Period {
  const today = Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate())
  return { from: dayString(today - (days - 1) * DAY_MS), through: dayString(today), days }
}

export function periodBounds(period: Period) {
  return {
    from: new Date(period.from).toISOString(),
    to: new Date(Date.parse(period.through) + DAY_MS).toISOString()
  }
}

function badReport(): never {
  throw new Error("Invalid report response")
}

function record(value: unknown): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return badReport()
  // The object check establishes a record whose individual properties are still unknown.
  return value as Record<string, unknown>
}

function label(value: unknown): string {
  return typeof value === "string" && value.length > 0 ? value : badReport()
}

function count(value: unknown): number {
  // JSON numeric fields beyond this range may have lost digits during parsing.
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : badReport()
}

function attodollars(value: unknown): bigint {
  // The self-hosted report serializes its exact i128 estimate as decimal text.
  return typeof value === "string" && /^(?:0|[1-9]\d{0,38})$/.test(value) ? BigInt(value) : badReport()
}

function nullable<T>(value: unknown, read: (value: unknown) => T): T | null {
  return value === null ? null : read(value)
}

function checkedEnvelope(value: unknown, period: Period) {
  const envelope = record(value)
  const bounds = periodBounds(period)
  if (envelope.from !== bounds.from || envelope.to !== bounds.to) return badReport()
  return { envelope, installationId: label(envelope.installationId) }
}

export function decodeReport(value: unknown, period: Period): Report {
  const { envelope, installationId } = checkedEnvelope(value, period)
  if (!Array.isArray(envelope.rows) || !Array.isArray(envelope.projects)) return badReport()

  const projects = new Map<string, string>()
  for (const value of envelope.projects) {
    const project = record(value)
    const id = label(project.id)
    if (projects.has(id)) return badReport()
    projects.set(id, label(project.name))
  }

  const rows = envelope.rows.map((value: unknown): UsageRow => {
    const row = record(value)
    const day = label(row.day)
    if (dayMillis(day) === undefined || day < period.from || day > period.through) return badReport()
    const events = count(row.events)
    const eventsWithoutPrice = count(row.eventsWithoutPrice)
    if (eventsWithoutPrice > events) return badReport()
    const estimatedCostUsdAttos = nullable(row.estimatedCostUsdAttos, attodollars)
    if (estimateMicros({ estimatedCostUsdAttos }) !== nullable(row.estimatedCostUsdMicros, value => BigInt(count(value)))) {
      return badReport()
    }
    return {
      day, events, eventsWithoutPrice, estimatedCostUsdAttos,
      projectId: nullable(row.projectId, label),
      source: label(row.source),
      model: label(row.model),
      inputTokens: count(row.inputTokens),
      outputTokens: count(row.outputTokens),
      cacheReadTokens: count(row.cacheReadTokens),
      cacheWriteTokens: count(row.cacheWriteTokens),
      reasoningTokens: count(row.reasoningTokens),
      reportedCostUsdMicros: nullable(row.reportedCostUsdMicros, value => BigInt(count(value)))
    }
  })
  return { installationId, rows, projects }
}

export function decodeSessions(value: unknown, period: Period, expectedInstallation: string): Sessions {
  const { envelope, installationId } = checkedEnvelope(value, period)
  if (installationId !== expectedInstallation) return badReport()
  const countedFrom = nullable(envelope.countedFrom, label)
  if (countedFrom !== null && dayMillis(countedFrom) === undefined) return badReport()
  return { sessions: count(envelope.sessions), countedFrom }
}

export function sessionCoverage(
  counts: Sessions, period: Period
): "complete" | "partial" | "unavailable" {
  const { sessions, countedFrom } = counts
  if (countedFrom === null || countedFrom <= period.from) return "complete"
  // Late arrivals can still have raw sessions inside a previously rolled-up window.
  return countedFrom > period.through && sessions === 0 ? "unavailable" : "partial"
}

export const providers = ["openai", "anthropic", "google", "other"] as const
export type Provider = (typeof providers)[number]
export const providerNames: Record<Provider, string> = {
  openai: "OpenAI", anthropic: "Anthropic", google: "Google", other: "Other"
}

export function toolName(source: string): string {
  switch (source) {
    case "claude_code": return "Claude Code"
    case "codex": return "Codex"
    case "gemini_cli": return "Gemini CLI"
    case "copilot": return "Copilot"
    case "opencode": return "OpenCode"
    default: return source
  }
}

export function providerOf(row: Pick<UsageRow, "model" | "source">): Provider {
  const model = row.model.toLowerCase()
  if (/^(?:anthropic\/)?claude-/.test(model)) return "anthropic"
  if (/^(?:openai\/)?(?:gpt-|o\d+(?=$|[-.])|codex(?=$|-))/.test(model)) return "openai"
  if (/^(?:google\/)?gemini-/.test(model)) return "google"
  switch (row.source) {
    case "claude_code": return "anthropic"
    case "codex": return "openai"
    case "gemini_cli": return "google"
    default: return "other"
  }
}

export function selectedRows(rows: readonly UsageRow[], filters: Filters): UsageRow[] {
  return rows.filter(row =>
    (filters.project.kind === "all" || row.projectId === (filters.project.kind === "project" ? filters.project.id : null)) &&
    (filters.source === null || row.source === filters.source) &&
    (filters.day === null || row.day === filters.day)
  )
}

export function isUnfiltered(filters: Filters): boolean {
  return filters.project.kind === "all" && filters.source === null && filters.day === null
}

export function emptyTotals(): Totals {
  return {
    events: 0, inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, reasoningTokens: 0,
    reportedCostUsdMicros: null, estimatedCostUsdAttos: null, eventsWithoutPrice: 0
  }
}

function addCost(a: bigint | null, b: bigint | null): bigint | null {
  return a === null ? b : b === null ? a : a + b
}

export function addTotals(a: Totals, b: Totals): Totals {
  return {
    events: a.events + b.events,
    inputTokens: a.inputTokens + b.inputTokens,
    outputTokens: a.outputTokens + b.outputTokens,
    cacheReadTokens: a.cacheReadTokens + b.cacheReadTokens,
    cacheWriteTokens: a.cacheWriteTokens + b.cacheWriteTokens,
    reasoningTokens: a.reasoningTokens + b.reasoningTokens,
    reportedCostUsdMicros: addCost(a.reportedCostUsdMicros, b.reportedCostUsdMicros),
    estimatedCostUsdAttos: addCost(a.estimatedCostUsdAttos, b.estimatedCostUsdAttos),
    eventsWithoutPrice: a.eventsWithoutPrice + b.eventsWithoutPrice
  }
}

export function estimateMicros({ estimatedCostUsdAttos }: Pick<Totals, "estimatedCostUsdAttos">): bigint | null {
  return estimatedCostUsdAttos === null ? null : (estimatedCostUsdAttos + ATTOS_PER_MICRO / 2n) / ATTOS_PER_MICRO
}

export function totalCost(totals: Totals): bigint | null {
  return addCost(totals.reportedCostUsdMicros, estimateMicros(totals))
}

export function exactTotalAttos(totals: Totals): bigint {
  return (totals.reportedCostUsdMicros ?? 0n) * ATTOS_PER_MICRO + (totals.estimatedCostUsdAttos ?? 0n)
}

export function totalTokens(totals: Totals): number {
  return totals.inputTokens + totals.cacheReadTokens + totals.cacheWriteTokens + totals.outputTokens
}

export type ChartMeasure = "cost" | "tokens" | "requests"

export function chartValue(totals: Totals, measure: ChartMeasure): number {
  switch (measure) {
    // Plot the exact provider shares so individually sub-micro amounts stay additive.
    case "cost": return Number(exactTotalAttos(totals)) / Number(ATTOS_PER_MICRO)
    case "tokens": return totalTokens(totals)
    case "requests": return totals.events
  }
}

export type ChartMode = "lines" | "bars"
const CHART_MODE_KEY = "tokenmetry.dashboard.chartMode"
type ModeStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">
const browserStorage = (): ModeStorage => localStorage

export function readChartMode(getStorage = browserStorage): ChartMode {
  try {
    return getStorage().getItem(CHART_MODE_KEY) === "bars" ? "bars" : "lines"
  } catch {
    return "lines"
  }
}

export function saveChartMode(mode: ChartMode, getStorage = browserStorage): void {
  try {
    const storage = getStorage()
    if (mode === "bars") storage.setItem(CHART_MODE_KEY, mode)
    else storage.removeItem(CHART_MODE_KEY)
  } catch {
    // The preference still applies until the page closes.
  }
}

export function cacheReadShare(totals: Totals): number | null {
  const prompt = totals.inputTokens + totals.cacheReadTokens + totals.cacheWriteTokens
  return prompt > 0 ? totals.cacheReadTokens / prompt : null
}

export function projectName(projectId: string | null, projects: ReadonlyMap<string, string>): string {
  return projectId === null ? "Unallocated" : projects.get(projectId) ?? projectId
}

export type DailyBucket = { day: string; totals: Totals; byProvider: Map<Provider, Totals> }

export function dailyBuckets(period: Period, rows: readonly UsageRow[]): DailyBucket[] {
  const days = new Map<string, DailyBucket>()
  for (let offset = 0; offset < period.days; offset++) {
    const day = dayString(Date.parse(period.from) + offset * DAY_MS)
    days.set(day, { day, totals: emptyTotals(), byProvider: new Map() })
  }

  for (const row of rows) {
    const bucket = days.get(row.day)
    if (!bucket) continue
    const provider = providerOf(row)
    bucket.totals = addTotals(bucket.totals, row)
    bucket.byProvider.set(provider, addTotals(bucket.byProvider.get(provider) ?? emptyTotals(), row))
  }
  return [...days.values()]
}

export type Breakdown = { name: string; provider: Provider | null; totals: Totals }

export function breakdown(
  rows: readonly UsageRow[],
  projects: ReadonlyMap<string, string>,
  dimension: "model" | "project"
): Breakdown[] {
  const groups = new Map<string | null, Breakdown>()
  for (const row of rows) {
    const provider = dimension === "model" ? providerOf(row) : null
    const key = dimension === "model" ? JSON.stringify([row.model, provider]) : row.projectId
    const group = groups.get(key)
    const name = dimension === "model" ? row.model : projectName(row.projectId, projects)
    groups.set(key, { name, provider, totals: addTotals(group?.totals ?? emptyTotals(), row) })
  }
  return [...groups.values()].sort((a, b) =>
    Number((totalCost(b.totals) ?? -1n) - (totalCost(a.totals) ?? -1n)) ||
    totalTokens(b.totals) - totalTokens(a.totals) || a.name.localeCompare(b.name)
  )
}

// Text cells can start a spreadsheet formula even after leading whitespace.
function csvText(text: string): string {
  const safe = /^(?:[\t\r\n]|[\s\u0000-\u001f\ufeff]*[=+\-@＝＋－＠])/.test(text) ? "'" + text : text
  return '"' + safe.replaceAll('"', '""') + '"'
}

function dollars(micros: bigint | null): string {
  if (micros === null) return ""
  return (micros / 1_000_000n) + "." + (micros % 1_000_000n).toString().padStart(6, "0")
}

export function usageCsv(rows: readonly UsageRow[], projects: ReadonlyMap<string, string>): string {
  const header = "date_utc,project_id,project,tool,provider,model,requests,input_tokens,cache_read_tokens,cache_write_tokens,output_tokens,reasoning_tokens,all_tokens,reported_cost_usd,estimated_cost_usd,requests_without_price"
  const groups = new Map<string, UsageRow>()
  for (const row of rows) {
    const key = JSON.stringify([row.day, row.projectId, row.source, row.model])
    const totals = addTotals(groups.get(key) ?? emptyTotals(), row)
    groups.set(key, { day: row.day, projectId: row.projectId, source: row.source, model: row.model, ...totals })
  }

  const lines = [...groups.values()].map(row => [
    row.day, csvText(row.projectId ?? ""), csvText(projectName(row.projectId, projects)), csvText(toolName(row.source)),
    csvText(providerNames[providerOf(row)]), csvText(row.model), row.events, row.inputTokens, row.cacheReadTokens,
    row.cacheWriteTokens, row.outputTokens, row.reasoningTokens, totalTokens(row), dollars(row.reportedCostUsdMicros),
    dollars(estimateMicros(row)), row.eventsWithoutPrice
  ].join(","))
  return [header, ...lines, ""].join("\r\n")
}
