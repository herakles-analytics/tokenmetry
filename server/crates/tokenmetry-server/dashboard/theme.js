// Set the theme before paint. Only the appearance preference goes into storage.
(() => {
  const key = "tokenmetry.dashboard.theme"
  const root = document.documentElement
  try {
    if (localStorage.getItem(key) === "neutral") root.dataset.theme = "neutral"
  } catch {
    // The default theme works with storage disabled.
  }

  document.addEventListener("DOMContentLoaded", () => {
    const select = document.getElementById("theme")
    if (!(select instanceof HTMLSelectElement)) return
    select.value = root.dataset.theme === "neutral" ? "neutral" : "tokenmetry"
    select.addEventListener("change", () => {
      const neutral = select.value === "neutral"
      if (neutral) root.dataset.theme = "neutral"
      else delete root.dataset.theme
      try {
        if (neutral) localStorage.setItem(key, "neutral")
        else localStorage.removeItem(key)
      } catch {
        // The current view can still change themes.
      }
    })
  }, { once: true })
})()
