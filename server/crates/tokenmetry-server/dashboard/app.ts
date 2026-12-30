import {
  addTotals, breakdown, cacheReadShare, chartValue, customPeriod, dailyBuckets, decodeReport, decodeSessions,
  emptyTotals, estimateMicros, isUnfiltered, periodBounds, projectName, providerNames, providers, readChartMode,
  rollingPeriod, saveChartMode, selectedRows, sessionCoverage, toolName,
  totalCost, totalTokens, usageCsv
} from "./model.js"
import type { ChartMeasure, ChartMode, DailyBucket, Filters, Period, Provider, Report, Sessions, Totals } from "./model.js"

function element<T extends HTMLElement>(id: string, type: { new(): T }): T {
  const match = document.getElementById(id)
  if (!(match instanceof type)) throw new Error("Missing dashboard element: " + id)
  return match
}

const html = (id: string) => element(id, HTMLElement)
const button = (id: string) => element(id, HTMLButtonElement)
const input = (id: string) => element(id, HTMLInputElement)
const select = (id: string) => element(id, HTMLSelectElement)
const form = (id: string) => element(id, HTMLFormElement)

const periodSelect = select("period")
const projectSelect = select("project")
const toolSelect = select("tool")
const exportButton = button("export")
const readToken = input("read-token")
const loadState = html("load-state")
const reportPanel = html("report")
const unlockPanel = html("unlock")

const whole = new Intl.NumberFormat("en-US")
const currency = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" })
const microCurrency = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 6 })
const compact = new Intl.NumberFormat("en-US", { notation: "compact", maximumFractionDigits: 2 })
const percent = new Intl.NumberFormat("en-US", { style: "percent", maximumFractionDigits: 1 })
const calendar = new Intl.DateTimeFormat("en", { day: "numeric", month: "short", year: "numeric", timeZone: "UTC" })
const axisDay = new Intl.DateTimeFormat("en", { day: "numeric", month: "short", timeZone: "UTC" })
const number = (value: number) => whole.format(value)
const date = (value: string) => calendar.format(new Date(value))
function money(micros: bigint | null): string {
  if (micros === null) return "—"
  if (micros > 0n && micros < 10_000n) return "< $0.01"
  const cents = (micros + 5_000n) / 10_000n
  const fraction = (cents % 100n).toString().padStart(2, "0")
  return currency.formatToParts(cents / 100n)
    .map(part => part.type === "fraction" ? fraction : part.value).join("")
}

type SessionState =
  | { kind: "idle" | "loading" | "error" }
  | { kind: "ready"; counts: Sessions }

let token = ""
let active: AbortController | undefined
let report: Report | undefined
let sessions: SessionState = { kind: "idle" }
let period = rollingPeriod(30)
let filters: Filters = { project: { kind: "all" }, source: null, day: null }
let grouping: "model" | "project" = "model"
let chartDays: DailyBucket[] = []
let chartMode: ChartMode = readChartMode()
let chartMeasure: ChartMeasure = "cost"

const chartMeasures = {
  cost: { heading: "Daily cost", caption: "USD", detail: (totals: Totals) => money(totalCost(totals)) },
  tokens: { heading: "Daily tokens", caption: "All token kinds", detail: (totals: Totals) => number(totalTokens(totals)) },
  requests: { heading: "Daily requests", caption: "Recorded usage events", detail: (totals: Totals) => number(totals.events) }
}

function node<K extends keyof HTMLElementTagNameMap>(tag: K, text?: string, className?: string): HTMLElementTagNameMap[K] {
  const value = document.createElement(tag)
  if (text !== undefined) value.textContent = text
  if (className) value.className = className
  return value
}

function svg<K extends keyof SVGElementTagNameMap>(tag: K, attrs: Record<string, string | number>): SVGElementTagNameMap[K] {
  const value = document.createElementNS("http://www.w3.org/2000/svg", tag)
  for (const [key, attr] of Object.entries(attrs)) value.setAttribute(key, String(attr))
  return value
}

function setText(id: string, text: string) {
  html(id).textContent = text
}

function announce(text: string) {
  setText("status", text)
}

function swatch(provider: Provider) {
  const icon = node("span", undefined, "swatch " + provider)
  icon.setAttribute("aria-hidden", "true")
  return icon
}

function rangeCaption() {
  const days = period.days === 1 ? date(period.from) : date(period.from) + " – " + date(period.through)
  const project = filters.project.kind === "all" ? "All projects" : filters.project.kind === "unallocated"
    ? "Unallocated" : projectName(filters.project.id, report?.projects ?? new Map())
  const tool = filters.source === null ? "All tools" : toolName(filters.source)
  setText("period-caption", [days, project, tool, "UTC days"].join(" · "))
}

function statePanel(title: string, message: string, retry = false) {
  loadState.replaceChildren(node("h2", title), node("p", message))
  if (retry) {
    const action = node("button", "Retry", "primary")
    action.type = "button"
    action.addEventListener("click", () => void loadReport())
    loadState.append(action)
  }
  loadState.hidden = false
  announce(message)
}

function resetView() {
  report = undefined
  sessions = { kind: "idle" }
  chartDays = []
  reportPanel.hidden = true
  html("sections").hidden = true
  unlockPanel.hidden = true
  projectSelect.disabled = true
  toolSelect.disabled = true
  exportButton.disabled = true
  // Remove previous report content and filters immediately on an access change.
  for (const id of ["provider-totals", "chart", "day-inspection", "daily-table", "breakdown-table", "token-bar", "token-kinds"]) {
    html(id).replaceChildren()
  }
  for (const id of ["total-cost", "reported", "estimated", "tokens", "cache-share", "requests", "sessions", "sessions-note",
    "missing-prices", "unallocated", "empty-selection", "selected-day"]) setText(id, "")
  projectSelect.replaceChildren(new Option("All projects", ""))
  toolSelect.replaceChildren(new Option("All tools", ""))
}

class ReadDenied extends Error {}

async function fetchReport(name: "breakdown" | "sessions", bounds: ReturnType<typeof periodBounds>, signal: AbortSignal): Promise<unknown> {
  const headers = token ? { Authorization: "Bearer " + token } : undefined
  const response = await fetch("/api/v1/reports/" + name + "?" + new URLSearchParams(bounds), {
    ...(headers ? { headers } : {}),
    signal, mode: "same-origin", credentials: "omit", redirect: "error", cache: "no-store"
  })
  if (response.status === 401 || response.status === 403) throw new ReadDenied()
  if (!response.ok) throw new Error("Report request failed")
  return response.json()
}

const safeTokenOrigin = location.protocol === "https:" ||
  (location.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(location.hostname))

function showUnlock(deniedToken: boolean) {
  active?.abort()
  active = undefined
  token = ""
  filters = { project: { kind: "all" }, source: null, day: null }
  resetView()
  rangeCaption()
  loadState.hidden = true
  unlockPanel.hidden = false
  button("forget-token").hidden = true
  form("token-form").hidden = !safeTokenOrigin
  setText("unlock-message", deniedToken ? "The server refused that token. Enter a current read token." :
    "This server requires a read token to show usage.")
  if (!safeTokenOrigin) setText("token-help", "Open this dashboard over HTTPS before entering a read token.")
  announce(html("unlock-message").textContent ?? "")
  if (deniedToken && safeTokenOrigin) readToken.focus()
}

async function loadReport() {
  active?.abort()
  const request = new AbortController()
  active = request
  const requestedPeriod = period
  resetView()
  rangeCaption()
  statePanel("Loading usage", "Reading this period from your ledger.")
  button("forget-token").hidden = token === ""

  try {
    const data = decodeReport(await fetchReport("breakdown", periodBounds(requestedPeriod), request.signal), requestedPeriod)
    if (active !== request) return
    report = data
    loadState.hidden = true
    html("sections").hidden = false
    reportPanel.hidden = false
    refreshFilterOptions(data)
    refreshReport()
  } catch (error) {
    if (active !== request) return
    if (error instanceof ReadDenied) showUnlock(token !== "")
    else statePanel("Usage could not be loaded", "Check that the server is reachable and try again.", true)
  }
}

async function loadSessions() {
  if (!report || !active || sessions.kind !== "idle" || !isUnfiltered(filters)) return
  const request = active
  const requestedPeriod = period
  const installation = report.installationId
  sessions = { kind: "loading" }
  try {
    const counts = decodeSessions(await fetchReport("sessions", periodBounds(requestedPeriod), request.signal), requestedPeriod, installation)
    if (active !== request) return
    sessions = { kind: "ready", counts }
  } catch (error) {
    if (active !== request) return
    if (error instanceof ReadDenied) {
      showUnlock(token !== "")
      return
    }
    sessions = { kind: "error" }
  }
  renderSessions()
}

function refreshFilterOptions(data: Report) {
  const projects = new Map(data.projects)
  for (const row of data.rows) {
    const id = row.projectId
    if (id !== null && !projects.has(id)) projects.set(id, id)
  }
  if (filters.project.kind === "project" && !projects.has(filters.project.id)) {
    const { id } = filters.project
    projects.set(id, id)
  }
  projectSelect.replaceChildren(new Option("All projects", ""), new Option("Unallocated", "unallocated"))
  for (const [id, name] of [...projects].sort((a, b) => a[1].localeCompare(b[1]) || a[0].localeCompare(b[0]))) {
    projectSelect.add(new Option(name, "project:" + id))
  }
  projectSelect.value = filters.project.kind === "project" ? "project:" + filters.project.id :
    filters.project.kind === "unallocated" ? "unallocated" : ""
  projectSelect.disabled = false

  const tools = new Set(data.rows.map(row => row.source))
  if (filters.source !== null) tools.add(filters.source)
  toolSelect.replaceChildren(new Option("All tools", ""))
  for (const source of [...tools].sort((a, b) => toolName(a).localeCompare(toolName(b)))) {
    toolSelect.add(new Option(toolName(source), source))
  }
  toolSelect.value = filters.source ?? ""
  toolSelect.disabled = false
}

function renderSessions() {
  let value = "—"
  let note = "Unavailable for this selection"
  if (isUnfiltered(filters)) {
    switch (sessions.kind) {
      case "idle":
      case "loading":
        note = "Loading session counts"
        break
      case "error":
        note = "Session counts could not be loaded"
        break
      case "ready": {
        const coverage = sessionCoverage(sessions.counts, period)
        if (coverage === "unavailable") {
          note = "Outside raw session history"
        } else {
          value = number(sessions.counts.sessions)
          note = coverage === "partial" ? "Partial raw history" : "Distinct sessions"
        }
      }
    }
  }
  setText("sessions", value)
  setText("sessions-note", note)
}

function renderProviderTotals(totals: Map<Provider, Totals>) {
  const items = providers.flatMap(provider => {
    const total = totals.get(provider)
    if (!total) return []
    const item = node("li")
    item.append(swatch(provider), node("span", providerNames[provider]), node("strong", money(totalCost(total))))
    return [item]
  })
  html("provider-totals").replaceChildren(...items)
}

function usageTable(headers: readonly string[], label: string) {
  const table = node("table")
  table.setAttribute("aria-label", label)
  const row = table.createTHead().insertRow()
  for (const title of headers) {
    const cell = node("th", title)
    cell.scope = "col"
    row.append(cell)
  }
  return table
}

function costCells(row: HTMLTableRowElement, totals: Totals) {
  for (const amount of [totals.reportedCostUsdMicros, estimateMicros(totals), totalCost(totals)]) {
    row.insertCell().textContent = money(amount)
  }
}

function inspectDay(bucket: DailyBucket) {
  const { detail } = chartMeasures[chartMeasure]
  const entries = providers.flatMap(provider => {
    const total = bucket.byProvider.get(provider)
    if (!total) return []
    const item = node("span", undefined, "day-provider")
    item.append(swatch(provider), node("span", providerNames[provider] + " " + detail(total)))
    return [item]
  })
  const total = detail(bucket.totals)
  html("day-inspection").replaceChildren(node("strong", date(bucket.day)), node("span", total + " total"), ...entries)
}

function selectDay(day: string) {
  filters = { ...filters, day: filters.day === day ? null : day }
  renderSelection()
  for (const control of html("chart").querySelectorAll<HTMLButtonElement>("[data-day]")) {
    control.setAttribute("aria-pressed", String(control.dataset.day === filters.day))
  }
  for (const control of html("daily-table").querySelectorAll<HTMLButtonElement>("[data-day]")) {
    control.setAttribute("aria-pressed", String(control.dataset.day === filters.day))
  }
}

function nextDayControl(index: number, event: KeyboardEvent, controls: HTMLButtonElement[]) {
  const destinations: Record<string, number> = {
    ArrowLeft: index - 1, ArrowRight: index + 1, Home: 0, End: controls.length - 1
  }
  const value = destinations[event.key]
  if (value === undefined) return
  event.preventDefault()
  const target = controls[Math.max(0, Math.min(controls.length - 1, value))]
  target?.focus()
}

function renderChart(days: DailyBucket[]) {
  const { detail } = chartMeasures[chartMeasure]
  const value = (totals: Totals) => chartValue(totals, chartMeasure)
  const byDay = days.map(day => providers.map(provider => {
    const totals = day.byProvider.get(provider)
    return totals ? value(totals) : 0
  }))
  const peak = chartMode === "bars" ? Math.max(0, ...days.map(day => value(day.totals))) : Math.max(0, ...byDay.flat())
  const isCost = chartMeasure === "cost"
  const step = isCost
    ? peak === 0 ? 1_000_000 : 10 ** Math.max(0, Math.floor(Math.log10(peak)))
    : peak <= 4 ? 1 : Math.max(1, 10 ** Math.floor(Math.log10(peak / 4)))
  const unit = isCost ? step : step * 4
  const limit = Math.ceil(Math.max(peak, unit) / unit) * unit
  const plotHeight = 120
  const plot = svg("svg", {
    viewBox: "0 0 " + days.length * 10 + " " + plotHeight,
    preserveAspectRatio: "none", "aria-hidden": "true", class: "plot"
  })
  for (let tick = 0; tick <= 4; tick++) {
    const y = Math.min(plotHeight - 0.5, Math.max(0.5, plotHeight * tick / 4))
    plot.append(svg("line", { x1: 0, y1: y, x2: days.length * 10, y2: y, class: "chart-rule", "vector-effect": "non-scaling-stroke" }))
  }

  const heightOf = (amount: number) => amount * plotHeight / limit
  if (chartMode === "bars") {
    for (const [dayIndex, amounts] of byDay.entries()) {
      let y = plotHeight
      for (const [providerIndex, provider] of providers.entries()) {
        const height = heightOf(amounts[providerIndex] ?? 0)
        if (height <= 0) continue
        y -= height
        plot.append(svg("rect", { x: dayIndex * 10 + 1.5, y, width: 7, height, class: "bar " + provider }))
      }
    }
  } else {
    for (const [providerIndex, provider] of providers.entries()) {
      const amounts = byDay.map(day => day[providerIndex] ?? 0)
      if (!amounts.some(amount => amount > 0)) continue
      const points = amounts.map((amount, index) => (index * 10 + 5) + "," + Math.min(plotHeight - 0.5, plotHeight - heightOf(amount)))
      const [point] = points
      if (points.length === 1 && point !== undefined) points.push(point)
      plot.append(svg("polyline", { points: points.join(" "), class: "trend-line " + provider, "vector-effect": "non-scaling-stroke" }))
    }
  }

  const chartControls = node("div", undefined, "chart-controls")
  const controls: HTMLButtonElement[] = []
  for (const [index, bucket] of days.entries()) {
    const day = node("button", undefined, "chart-day")
    day.type = "button"
    day.dataset.day = bucket.day
    const cost = totalCost(bucket.totals)
    const providerValues = providers.flatMap(provider => {
      const total = bucket.byProvider.get(provider)
      return !total || (isCost && totalCost(total) === null) ? [] : [providerNames[provider] + " " + detail(total)]
    })
    const requests = number(bucket.totals.events) + (bucket.totals.events === 1 ? " request" : " requests")
    const metric = isCost ? (cost === null ? "no cost available" : detail(bucket.totals) + " API-equivalent cost") :
      chartMeasure === "tokens" ? detail(bucket.totals) + " tokens" : requests
    day.setAttribute("aria-label", [
      date(bucket.day) + " UTC", metric, ...(chartMeasure === "requests" ? [] : [requests]), ...providerValues
    ].join(", "))
    day.setAttribute("aria-pressed", String(filters.day === bucket.day))
    day.tabIndex = index === 0 ? 0 : -1
    day.addEventListener("focus", () => {
      for (const control of controls) control.tabIndex = control === day ? 0 : -1
      inspectDay(bucket)
    })
    day.addEventListener("pointerenter", () => inspectDay(bucket))
    day.addEventListener("click", () => selectDay(bucket.day))
    day.addEventListener("keydown", event => nextDayControl(index, event, controls))
    chartControls.append(day)
    controls.push(day)
  }

  const axis = node("div", undefined, "chart-axis")
  axis.setAttribute("aria-hidden", "true")
  for (let tick = 4; tick >= 0; tick--) {
    const value = limit * tick / 4
    axis.append(node("span", isCost
      ? (value > 0 && value < 10_000 ? microCurrency : currency).format(value / 1_000_000)
      : compact.format(value)))
  }
  const canvas = node("div", undefined, "chart-canvas")
  canvas.append(plot, chartControls)
  const labels = node("div", undefined, "chart-dates")
  labels.setAttribute("aria-hidden", "true")
  const first = days.at(0)
  const last = days.at(-1)
  if (first) labels.append(node("span", axisDay.format(new Date(first.day))))
  if (last && last !== first) labels.append(node("span", axisDay.format(new Date(last.day))))
  const grid = node("div", undefined, days.length > 90 ? "chart-grid dense" : "chart-grid")
  grid.append(axis, canvas, labels)
  html("chart").replaceChildren(grid)

  const preview = days.find(day => day.day === filters.day) ?? days.findLast(day => day.totals.events > 0) ?? days.at(0)
  if (preview) inspectDay(preview)
}

function renderDailyTable(days: readonly DailyBucket[]) {
  const isCost = chartMeasure === "cost"
  const { heading, caption, detail } = chartMeasures[chartMeasure]
  const activeProviders = providers.filter(provider => days.some(day => day.byProvider.has(provider)))
  const table = usageTable([
    "UTC day", ...(isCost ? ["Requests", "Reported", "Estimated"] : []),
    "Total", ...activeProviders.map(provider => providerNames[provider])
  ], heading + " · " + caption)
  const body = table.createTBody()
  for (const bucket of days) {
    const row = body.insertRow()
    const heading = node("th")
    heading.scope = "row"
    const control = node("button", date(bucket.day), "link-button")
    control.type = "button"
    control.dataset.day = bucket.day
    control.setAttribute("aria-pressed", String(filters.day === bucket.day))
    control.addEventListener("click", () => {
      selectDay(bucket.day)
      inspectDay(bucket)
    })
    heading.append(control)
    row.append(heading)
    if (isCost) {
      row.insertCell().textContent = number(bucket.totals.events)
      costCells(row, bucket.totals)
    } else {
      row.insertCell().textContent = detail(bucket.totals)
    }
    for (const provider of activeProviders) {
      const totals = bucket.byProvider.get(provider)
      row.insertCell().textContent = totals ? detail(totals) : "—"
    }
  }
  html("daily-table").replaceChildren(table)
}

const kinds: ReadonlyArray<{
  key: "inputTokens" | "cacheReadTokens" | "cacheWriteTokens" | "outputTokens" | "reasoningTokens"
  name: string
  style: string
}> = [
  { key: "inputTokens", name: "Input", style: "input" },
  { key: "cacheReadTokens", name: "Cache read", style: "cache-read" },
  { key: "cacheWriteTokens", name: "Cache write", style: "cache-write" },
  { key: "outputTokens", name: "Output", style: "output" },
  { key: "reasoningTokens", name: "Of which reasoning", style: "reasoning" }
]

function renderTokenKinds(totals: Totals) {
  const all = totalTokens(totals)
  const bar = svg("svg", { viewBox: "0 0 1000 14", preserveAspectRatio: "none", "aria-hidden": "true" })
  const rows = []
  let x = 0
  for (const { key, name, style } of kinds) {
    const count = totals[key]
    if (all > 0 && key !== "reasoningTokens") {
      const width = count / all * 1000
      bar.append(svg("rect", { x, y: 0, width, height: 14, class: "kind " + style }))
      x += width
    }
    const row = node("div", undefined, key === "reasoningTokens" ? "reasoning-row" : "")
    const term = node("dt")
    if (key !== "reasoningTokens") {
      const marker = node("span", undefined, "swatch kind " + style)
      marker.setAttribute("aria-hidden", "true")
      term.append(marker)
    }
    term.append(document.createTextNode(name))
    row.append(term, node("dd", number(count)))
    rows.push(row)
  }
  html("token-bar").replaceChildren(bar)
  html("token-kinds").replaceChildren(...rows)
}

function renderBreakdown(data: Report, rows: Report["rows"], totals: Totals) {
  const groups = breakdown(rows, data.projects, grouping)
  button("by-model").setAttribute("aria-pressed", String(grouping === "model"))
  button("by-project").setAttribute("aria-pressed", String(grouping === "project"))
  const target = html("breakdown-table")
  if (groups.length === 0) {
    target.replaceChildren(node("p", "No usage to break down for this selection.", "table-empty"))
    return
  }
  const table = usageTable([grouping === "model" ? "Model" : "Project", "Requests", "Tokens", "Reported", "Estimated", "Total USD"],
    "Usage breakdown by " + grouping)
  const body = table.createTBody()
  const writeRow = (row: HTMLTableRowElement, name: string, sum: Totals, provider: Provider | null) => {
    const heading = node("th")
    heading.scope = "row"
    heading.append(node("span", name, grouping === "model" && provider ? "model-name" : ""))
    if (provider) {
      const identity = node("span", undefined, "model-provider")
      identity.append(swatch(provider), node("span", providerNames[provider]))
      heading.append(identity)
    }
    row.append(heading)
    row.insertCell().textContent = number(sum.events)
    row.insertCell().textContent = number(totalTokens(sum))
    costCells(row, sum)
  }
  for (const group of groups) writeRow(body.insertRow(), group.name, group.totals, group.provider)
  writeRow(table.createTFoot().insertRow(), "Total", totals, null)
  target.replaceChildren(table)
}

function renderSelection() {
  if (!report) return
  const rows = selectedRows(report.rows, filters)
  const totals = rows.reduce(addTotals, emptyTotals())
  const projectTotals = rows.filter(row => row.projectId === null).reduce(addTotals, emptyTotals())
  const all = totalTokens(totals)
  const cached = cacheReadShare(totals)
  const total = totalCost(totals)
  const activeDay = filters.day === null ? undefined : chartDays.find(day => day.day === filters.day)
  const providerTotals = new Map<Provider, Totals>()
  for (const bucket of activeDay ? [activeDay] : chartDays) {
    for (const [provider, sum] of bucket.byProvider) {
      providerTotals.set(provider, addTotals(providerTotals.get(provider) ?? emptyTotals(), sum))
    }
  }

  rangeCaption()
  html("day-selection").hidden = filters.day === null
  setText("selected-day", filters.day === null ? "" : date(filters.day) + " · UTC")
  setText("total-cost", money(total))
  setText("reported", money(totals.reportedCostUsdMicros))
  setText("estimated", money(estimateMicros(totals)))
  renderProviderTotals(providerTotals)
  setText("tokens", number(all))
  setText("cache-share", cached === null ? "—" : percent.format(cached))
  setText("requests", number(totals.events))
  setText("missing-prices", number(totals.eventsWithoutPrice) + (totals.eventsWithoutPrice === 1 ? " request has" : " requests have") +
    " no price. Cost totals cover requests with reported or estimated cost.")
  setText("unallocated", number(projectTotals.events) + (projectTotals.events === 1 ? " request is" : " requests are") +
    " unallocated in this selection.")
  button("show-unallocated").hidden = projectTotals.events === 0 || filters.project.kind !== "all"

  html("empty-selection").hidden = rows.length > 0
  setText("empty-selection", isUnfiltered(filters)
    ? "No usage recorded for these UTC dates. Send usage from an enrolled client or change the period."
    : "No usage matches this selection. Change a filter or select the full period.")
  exportButton.disabled = rows.length === 0

  renderSessions()
  renderTokenKinds(totals)
  renderBreakdown(report, rows, totals)
  announce(number(totals.events) + (totals.events === 1 ? " request" : " requests") +
    (filters.day === null ? " in this selection." : " on " + date(filters.day) + " UTC."))
  void loadSessions()
}

function refreshReport() {
  if (!report) return
  const forPeriod = selectedRows(report.rows, { ...filters, day: null })
  chartDays = dailyBuckets(period, forPeriod)
  refreshChart()
  renderSelection()
}

function refreshChart() {
  const { heading, caption } = chartMeasures[chartMeasure]
  setText("trend-heading", heading)
  setText("trend-caption", caption + " · UTC days")
  setText("daily-table-summary", "View " + heading.toLowerCase() + " table")
  renderChart(chartDays)
  renderDailyTable(chartDays)
}

function choosePeriod(next: Period) {
  period = next
  filters = { ...filters, day: null }
  void loadReport()
}

function clearRangeError() {
  setText("range-error", "")
  input("start").removeAttribute("aria-invalid")
  input("end").removeAttribute("aria-invalid")
}

periodSelect.addEventListener("change", () => {
  const custom = periodSelect.value === "custom"
  form("custom-period").hidden = !custom
  clearRangeError()
  if (custom) {
    input("start").value = period.from
    input("end").value = period.through
    input("start").focus()
    return
  }
  switch (periodSelect.value) {
    case "7": choosePeriod(rollingPeriod(7)); break
    case "30": choosePeriod(rollingPeriod(30)); break
    case "90": choosePeriod(rollingPeriod(90)); break
  }
})

form("custom-period").addEventListener("input", clearRangeError)
form("custom-period").addEventListener("submit", event => {
  event.preventDefault()
  const next = customPeriod(input("start").value, input("end").value)
  if (next) {
    clearRangeError()
    choosePeriod(next)
  } else {
    setText("range-error", "Choose valid dates in order with a range of up to 366 days.")
    input("start").setAttribute("aria-invalid", "true")
    input("end").setAttribute("aria-invalid", "true")
    input("end").focus()
  }
})

projectSelect.addEventListener("change", () => {
  const value = projectSelect.value
  filters = { ...filters, project: value === "unallocated" ? { kind: "unallocated" } :
    value.startsWith("project:") ? { kind: "project", id: value.slice("project:".length) } : { kind: "all" } }
  refreshReport()
})

toolSelect.addEventListener("change", () => {
  filters = { ...filters, source: toolSelect.value || null }
  refreshReport()
})

function bindChartOptions<T extends string>(
  id: string, option: "chartMode" | "measure", values: readonly T[], current: () => T, apply: (choice: T) => void
) {
  const controls = Array.from(html(id).querySelectorAll<HTMLButtonElement>("button"))
  function update() {
    for (const control of controls) control.setAttribute("aria-pressed", String(control.dataset[option] === current()))
  }
  for (const control of controls) {
    const choice = values.find(value => value === control.dataset[option])
    if (choice === undefined) continue
    control.addEventListener("click", () => {
      if (choice === current()) return
      apply(choice)
      update()
      if (report) refreshChart()
    })
  }
  update()
}

bindChartOptions("chart-mode-toggle", "chartMode", ["lines", "bars"], () => chartMode, mode => {
  chartMode = mode
  saveChartMode(mode)
})
bindChartOptions("measure-toggle", "measure", ["cost", "tokens", "requests"], () => chartMeasure, measure => {
  chartMeasure = measure
})

button("reset-day").addEventListener("click", () => {
  if (filters.day === null) return
  const previous = filters.day
  selectDay(previous)
  for (const control of html("chart").querySelectorAll<HTMLButtonElement>("[data-day]")) {
    if (control.dataset.day === previous) control.focus()
  }
})

button("show-unallocated").addEventListener("click", () => {
  projectSelect.value = "unallocated"
  filters = { ...filters, project: { kind: "unallocated" } }
  refreshReport()
  projectSelect.focus()
})

for (const dimension of ["model", "project"] as const) {
  button("by-" + dimension).addEventListener("click", () => {
    grouping = dimension
    if (report) {
      const rows = selectedRows(report.rows, filters)
      renderBreakdown(report, rows, rows.reduce(addTotals, emptyTotals()))
    }
  })
}

form("token-form").addEventListener("submit", event => {
  event.preventDefault()
  const value = readToken.value.trim()
  readToken.value = ""
  if (!safeTokenOrigin || !value) return
  token = value
  void loadReport()
})

button("forget-token").addEventListener("click", () => {
  token = ""
  readToken.value = ""
  filters = { project: { kind: "all" }, source: null, day: null }
  void loadReport()
  periodSelect.focus()
})

exportButton.addEventListener("click", () => {
  if (!report) return
  const rows = selectedRows(report.rows, filters)
  if (rows.length === 0) return
  const csv = new Blob([usageCsv(rows, report.projects)], { type: "text/csv;charset=utf-8" })
  const url = URL.createObjectURL(csv)
  const link = node("a")
  link.href = url
  link.download = "tokenmetry-usage-" + (filters.day ?? (period.from + "_" + period.through)) + ".csv"
  link.click()
  // Allow the browser to start reading the download before releasing the blob.
  setTimeout(() => URL.revokeObjectURL(url), 1000)
})

void loadReport()
