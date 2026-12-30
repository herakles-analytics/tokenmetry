import { readFileSync, writeFileSync } from "node:fs"
import { stripTypeScriptTypes } from "node:module"

const check = process.argv.includes("--check")

for (const name of ["app", "model"]) {
  const source = new URL(name + ".ts", import.meta.url)
  const target = new URL(name + ".js", import.meta.url)
  const compiled = stripTypeScriptTypes(readFileSync(source, "utf8"), { mode: "strip" })
  const output = "// Generated from " + name + ".ts by build.ts.\n" +
    compiled.split("\n").map(line => line.trimEnd()).join("\n")
  if (check) {
    if (readFileSync(target, "utf8") !== output) {
      console.error("Regenerate " + name + ".js with dashboard/build.ts.")
      process.exitCode = 1
    }
  } else {
    writeFileSync(target, output)
  }
}
