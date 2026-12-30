import assert from "node:assert/strict"
import test from "node:test"
import {
  addTotals, breakdown, cacheReadShare, chartValue, customPeriod, dailyBuckets, decodeReport, decodeSessions, emptyTotals,
  estimateMicros, isUnfiltered, periodBounds, providerOf, readChartMode, rollingPeriod, saveChartMode, selectedRows, sessionCoverage,
  totalCost, totalTokens, usageCsv
} from "./model.ts"
import type { Filters, UsageRow } from "./model.ts"

const period = rollingPeriod(7, new Date("2026-12-30T00:01:00Z"))
const unfiltered: Filters = { project: { kind: "all" }, day: null, source: null }

const makeRow = (overrides: Partial<UsageRow> = {}): UsageRow => ({
  ...emptyTotals(),
  day: "2026-12-30", source: "opencode", model: "openai/gpt-6", projectId: "widget",
  events: 1, inputTokens: 10, outputTokens: 20, cacheReadTokens: 60, cacheWriteTokens: 30, reasoningTokens: 7,
  reportedCostUsdMicros: 1_234_567n,
  ...overrides
})

const envelope = (rows: readonly unknown[]) => ({
  installationId: "installation-one", ...periodBounds(period), rows, projects: [{ id: "widget", name: "Widget" }]
})

function wireRow(row: UsageRow) {
  return {
    ...row,
    reportedCostUsdMicros: row.reportedCostUsdMicros === null ? null : Number(row.reportedCostUsdMicros),
    estimatedCostUsdMicros: row.estimatedCostUsdAttos === null ? null : Number(estimateMicros(row)),
    estimatedCostUsdAttos: row.estimatedCostUsdAttos?.toString() ?? null
  }
}

test("rolling periods use whole UTC days and custom dates include the end date", () => {
  assert.deepEqual(period, { from: "2026-12-24", through: "2026-12-30", days: 7 })
  assert.deepEqual(periodBounds(period), { from: "2026-12-24T00:00:00.000Z", to: "2026-12-31T00:00:00.000Z" })
  const leapYear = customPeriod("2024-01-01", "2024-12-31")
  assert.equal(leapYear?.days, 366)
  assert.equal(customPeriod("2026-03-08", "2026-03-08")?.days, 1)
  for (const [from, to] of [
    ["2024-01-01", "2025-01-01"], ["2026-11-31", "2026-12-01"],
    ["2026-12-30", "2026-12-24"], ["2026-1-01", "2026-01-02"],
    ["9999-12-31", "9999-12-31"]
  ] as const) {
    assert.equal(customPeriod(from, to), undefined)
  }
})

test("report parsing refuses invalid dates, fields, and scope before rendering", () => {
  const decoded = makeRow({ estimatedCostUsdAttos: 400_000_000_000n })
  const valid = wireRow(decoded)
  const report = decodeReport(envelope([valid]), period)
  assert.deepEqual(report.rows, [decoded])
  assert.equal(report.projects.get("widget"), "Widget")
  for (const row of [
    { ...valid, day: "2026-12-31" },
    { ...valid, outputTokens: -1 },
    { ...valid, model: "" },
    { ...valid, projectId: 123 },
    { ...valid, events: Number.MAX_SAFE_INTEGER + 1 },
    { ...valid, reportedCostUsdMicros: "0" },
    { ...valid, estimatedCostUsdMicros: undefined },
    { ...valid, estimatedCostUsdAttos: undefined },
    { ...valid, estimatedCostUsdAttos: "-1" },
    { ...valid, estimatedCostUsdAttos: "0.4" },
    { ...valid, estimatedCostUsdAttos: 1 },
    { ...valid, estimatedCostUsdAttos: "1000000000000" },
    { ...valid, estimatedCostUsdAttos: null },
    { ...valid, eventsWithoutPrice: 2 }
  ]) {
    assert.throws(() => decodeReport(envelope([row]), period), /Invalid report response/)
  }
  assert.throws(() => decodeReport({ ...envelope([valid]), to: periodBounds(period).from }, period), /Invalid report response/)
  assert.throws(() => decodeReport({ ...envelope([valid]), projects: [{ id: "widget", name: false }] }, period), /Invalid report response/)
})

test("sessions match the report installation and carry the retention boundary", () => {
  const payload = { ...envelope([]), sessions: 2, countedFrom: "2026-12-28" }
  assert.deepEqual(decodeSessions(payload, period, "installation-one"), { sessions: 2, countedFrom: "2026-12-28" })
  assert.throws(() => decodeSessions(payload, period, "another-installation"), /Invalid report response/)
  assert.throws(() => decodeSessions({ ...payload, countedFrom: "2026-12-32" }, period, "installation-one"), /Invalid report response/)
})

test("late raw sessions remain visible even when the period has rolled up", () => {
  assert.equal(sessionCoverage({ sessions: 1, countedFrom: "2026-12-31" }, period), "partial")
  assert.equal(sessionCoverage({ sessions: 0, countedFrom: "2026-12-31" }, period), "unavailable")
  assert.equal(sessionCoverage({ sessions: 0, countedFrom: "2026-12-25" }, period), "partial")
  assert.equal(sessionCoverage({ sessions: 0, countedFrom: "2026-12-24" }, period), "complete")
})

test("project, tool and day selectors intersect while unallocated remains distinct", () => {
  const openCode = makeRow()
  const unallocated = makeRow({ projectId: null, day: "2026-12-29", model: "claude-sonnet-5" })
  const anotherDay = makeRow({ projectId: "unallocated", source: "codex", day: "2026-12-28" })
  const rows = [openCode, unallocated, anotherDay]
  assert.deepEqual(selectedRows(rows, {
    project: { kind: "project", id: "widget" }, source: "opencode", day: "2026-12-30"
  }), [openCode])
  assert.deepEqual(selectedRows(rows, { ...unfiltered, project: { kind: "unallocated" } }), [unallocated])
  assert.deepEqual(selectedRows(rows, { ...unfiltered, project: { kind: "project", id: "unallocated" } }), [anotherDay])
  assert.deepEqual(selectedRows(rows, { ...unfiltered, source: "codex", day: openCode.day }), [])
  assert.equal(isUnfiltered(unfiltered), true)
  assert.equal(isUnfiltered({ ...unfiltered, day: openCode.day }), false)
})

test("provider colors follow the model before falling back to the tool", () => {
  assert.equal(providerOf({ model: "anthropic/claude-sonnet-5", source: "codex" }), "anthropic")
  assert.equal(providerOf({ model: "openai/o3", source: "claude_code" }), "openai")
  assert.equal(providerOf({ model: "google/gemini-3.1-pro", source: "opencode" }), "google")
  assert.equal(providerOf({ model: "custom", source: "gemini_cli" }), "google")
  assert.equal(providerOf({ model: "o3rd-party", source: "opencode" }), "other")
})

test("aggregates preserve cost origin, zero values, missing prices and token kinds", () => {
  const reported = makeRow()
  const estimated = makeRow({ model: "claude-sonnet-5", projectId: null, reportedCostUsdMicros: null, estimatedCostUsdAttos: 0n })
  const missing = makeRow({ day: "2026-12-29", reportedCostUsdMicros: null, eventsWithoutPrice: 1 })
  const rows = [reported, estimated, missing]
  const totals = rows.reduce(addTotals, emptyTotals())

  assert.equal(totals.reportedCostUsdMicros, 1_234_567n)
  assert.equal(estimateMicros(totals), 0n)
  assert.equal(totals.eventsWithoutPrice, 1)
  assert.equal(totalCost(emptyTotals()), null)
  assert.equal(totalCost(estimated), 0n)
  assert.equal(totalTokens(totals), 360)
  assert.equal(cacheReadShare(totals), 0.6)
  assert.equal(cacheReadShare(emptyTotals()), null)
  assert.equal(totals.reasoningTokens, 21)

  const days = dailyBuckets(period, rows)
  assert.equal(days.length, 7)
  assert.equal(days[0]?.totals.events, 0)
  assert.equal(days[0]?.totals.reportedCostUsdMicros, null)
  assert.equal(days[5]?.totals.eventsWithoutPrice, 1)
  assert.equal(days[6]?.byProvider.get("anthropic")?.estimatedCostUsdAttos, 0n)
  assert.equal(totalCost(days[6]?.totals ?? emptyTotals()), 1_234_567n)

  const projects = breakdown(rows, new Map([["widget", "Widget"]]), "project")
  assert.deepEqual(projects.map(group => [group.name, group.totals.events]), [["Widget", 2], ["Unallocated", 1]])
})

test("dashboard and grouped CSV round estimates once after summing exact rows", () => {
  const row = wireRow(makeRow({ reportedCostUsdMicros: null, estimatedCostUsdAttos: 400_000_000_000n }))
  const { rows, projects } = decodeReport(envelope(["desktop", "laptop", "server"].map(device => ({ ...row, device }))), period)
  assert.equal(row.estimatedCostUsdMicros, 0)
  const total = rows.reduce(addTotals, emptyTotals())
  assert.equal(total.reportedCostUsdMicros, null)
  assert.equal(estimateMicros(total), 1n)
  assert.equal(totalCost(total), 1n)
  assert.equal(estimateMicros({ estimatedCostUsdAttos: 500_000_000_000n }), 1n)
  assert.match(usageCsv(rows, projects), /,3,30,180,90,60,21,360,,0\.000001,0\r\n$/)
})

test("daily chart stacks add to that day's cost, tokens and requests", () => {
  const rows = [
    makeRow({ estimatedCostUsdAttos: 400_000_000_000n, reportedCostUsdMicros: null }),
    makeRow({ model: "claude-sonnet-5", reportedCostUsdMicros: 1n, events: 2 }),
    makeRow({ model: "gemini-3.1-pro", reportedCostUsdMicros: null, eventsWithoutPrice: 1 }),
    makeRow({ day: "2026-12-29", inputTokens: 1000 })
  ]
  const buckets = dailyBuckets(period, rows)
  const today = buckets.at(-1)
  assert.ok(today)
  assert.equal(buckets[0]?.totals.events, 0)
  for (const [measure, expected] of [["cost", 1.4], ["tokens", 360], ["requests", 4]] as const) {
    assert.equal(chartValue(today.totals, measure), expected)
    assert.equal([...today.byProvider.values()].reduce((sum, total) => sum + chartValue(total, measure), 0), expected)
  }
})

test("chart mode persists separately from theme and defaults to Lines if it cannot be read", () => {
  const stored = new Map([["tokenmetry.dashboard.theme", "neutral"]])
  const getStorage = () => ({
    getItem: (key: string) => stored.get(key) ?? null,
    setItem: (key: string, value: string) => { stored.set(key, value) },
    removeItem: (key: string) => { stored.delete(key) }
  })
  const unavailable = () => { throw new Error("storage disabled") }
  assert.equal(readChartMode(getStorage), "lines")
  saveChartMode("bars", getStorage)
  assert.equal(readChartMode(getStorage), "bars")
  assert.equal(stored.get("tokenmetry.dashboard.theme"), "neutral")
  saveChartMode("lines", getStorage)
  assert.equal(stored.size, 1)
  stored.set("tokenmetry.dashboard.chartMode", "unknown")
  assert.equal(readChartMode(getStorage), "lines")
  assert.equal(readChartMode(unavailable), "lines")
  assert.doesNotThrow(() => saveChartMode("bars", unavailable))
})

test("CSV exports only selected usage and quotes formula-like labels", () => {
  const dangerous = makeRow({
    projectId: "=1+1", source: "opencode", model: "+untrusted", reportedCostUsdMicros: null, estimatedCostUsdAttos: 0n
  })
  const rows = selectedRows([makeRow(), dangerous, dangerous], { ...unfiltered, project: { kind: "project", id: "=1+1" } })
  const csv = usageCsv(rows, new Map([["=1+1", " \t@calc 'x', \"y\""]]))
  assert.equal(csv.split("\r\n").length, 3)
  assert.match(csv, /reasoning_tokens,all_tokens,reported_cost_usd,estimated_cost_usd/)
  assert.ok(csv.includes(`"'=1+1","' \t@calc 'x', ""y""","OpenCode","Other","'+untrusted",2,20,120,60,40,14,240,,0.000000,0`))
  assert.doesNotMatch(csv, /widget|gpt|1\.234567/)
})
