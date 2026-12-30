import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, constants, copyFileSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";

const editions = { client: "tokenmetry", server: "tokenmetry-server" };
const targets = { darwin: "aarch64-apple-darwin", arm64: "aarch64-unknown-linux-gnu", amd64: "x86_64-unknown-linux-gnu" };
const cargoRegistry = "registry+https://github.com/rust-lang/crates.io-index";
const noticeFile = /^(?:licen[cs]es?|notices?|copyright|copying|unlicense|authors|patents)(?:[._-]|$)/i;
const versionPattern = /^\d+\.\d+\.\d+$/;
type Edition = keyof typeof editions;
type CargoPackage = {
  name: string;
  version: string;
  source: string | null;
  manifest_path: string;
  license: string | null;
  license_file: string | null;
};

function requireCheck(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

function run(program: string, args: string[], cwd?: string, input?: Buffer) {
  return execFileSync(program, args, { cwd, input, maxBuffer: 128 * 1024 * 1024 });
}

function hash(data: Buffer) {
  return createHash("sha256").update(data).digest("hex");
}

function lines(data: Buffer) {
  return data.toString().split("\n").filter(Boolean);
}

function cargo(args: string[], edition: Edition) {
  return run("cargo", [...args, "--locked", "--offline"], edition);
}

function version(edition: Edition) {
  const name = editions[edition];
  const manifest = readFileSync(join(edition, "crates", name, "Cargo.toml"), "utf8");
  const result = /^version = "([^"]+)"$/m.exec(manifest)?.[1];
  requireCheck(result && versionPattern.test(result), "Invalid release version for " + name);
  return result;
}

function lockChecksums(edition: Edition) {
  const lock = readFileSync(join(edition, "Cargo.lock"), "utf8");
  const checksums = new Map<string, string>();
  for (const block of lock.split("[[package]]").slice(1)) {
    const name = /^name = "([^"]+)"$/m.exec(block)?.[1];
    const version = /^version = "([^"]+)"$/m.exec(block)?.[1];
    const checksum = /^checksum = "([a-f0-9]{64})"$/m.exec(block)?.[1];
    if (name && version && checksum) checksums.set(name + " " + version, checksum);
  }
  return checksums;
}

function dependencyNotices(pkg: CargoPackage, checksum: string | undefined, root: string) {
  const crate = pkg.name + "-" + pkg.version;
  requireCheck(pkg.source === cargoRegistry && /^[a-zA-Z0-9_.+-]+$/.test(crate), "Unexpected crate source or name");
  const registrySource = dirname(dirname(pkg.manifest_path));
  const archive = join(dirname(dirname(registrySource)), "cache", basename(registrySource), crate + ".crate");
  requireCheck(checksum && hash(readFileSync(archive)) === checksum, "Cargo archive differs from Cargo.lock for " + crate);

  const entries = lines(run("tar", ["-tzf", archive])).filter((entry) => !entry.endsWith("/"));
  const prefix = crate + "/";
  const files = entries.filter((entry) => noticeFile.test(basename(entry)) || entry.startsWith(prefix + "LICENSES/"));
  if (pkg.license_file) {
    const declared = prefix + pkg.license_file.replace(/^\.\//, "");
    requireCheck(entries.includes(declared), "Missing declared license for " + crate);
    if (!files.includes(declared)) files.push(declared);
  }
  requireCheck(files.length && (pkg.license || pkg.license_file), "Missing license evidence for " + crate);

  const destination = join(root, crate);
  for (const entry of files.sort()) {
    requireCheck(entry.startsWith(prefix) && entry.split("/").every((part) => part && part !== ".." && part !== "."),
      "Invalid notice path in " + crate);
    const file = join(destination, entry.slice(prefix.length));
    const data = run("tar", ["-xOzf", archive, entry]);
    requireCheck(data.length, "Empty notice file in " + crate);
    mkdirSync(dirname(file), { recursive: true, mode: 0o755 });
    writeFileSync(file, data, { flag: "wx", mode: 0o644 });
  }
  if (pkg.name === "libsqlite3-sys") {
    const source = run("tar", ["-xOzf", archive, prefix + "sqlite3/sqlite3.c"]);
    const header = lines(source).slice(0, 40).join("\n");
    requireCheck(header.includes("disclaims copyright"), "Bundled SQLite copyright notice missing");
    writeFileSync(join(destination, "SQLite-source-notice.txt"), header + "\n", { flag: "wx" });
  }
}

function addNotices(directory: string, edition: Edition, target: string) {
  const checksums = lockChecksums(edition);
  const metadata = JSON.parse(cargo(["metadata", "--format-version", "1", "--filter-platform", target], edition)
    .toString()) as { packages: CargoPackage[] };
  const names = new Set(lines(cargo(["tree", "--prefix", "none", "--edges", "normal,build", "--target", target,
    "--package", editions[edition], "--format", "{p}"], edition)).map((line) => {
    const entry = /^([\w-]+) v(\S+)/.exec(line);
    requireCheck(entry, "Unexpected Cargo dependency tree entry");
    return entry[1] + " " + entry[2];
  }));
  const files = join(directory, "third-party-licenses");
  const notices = [
    "# Third-party notices", "", "Target: " + target, "",
    "This inventory covers the locked Cargo build and runtime dependency graph.",
    "Upstream license and notice files are in third-party-licenses/.", "",
  ];
  for (const pkg of metadata.packages) {
    const identity = pkg.name + " " + pkg.version;
    if (!names.delete(identity) || pkg.source === null) continue;
    dependencyNotices(pkg, checksums.get(identity), files);
    notices.push("- " + identity + " — " + (pkg.license ?? pkg.license_file) +
      ". https://crates.io/crates/" + pkg.name + "/" + pkg.version);
  }
  requireCheck(names.size === 0, "Cargo tree and metadata disagree");

  const sysroot = run("rustc", ["--print", "sysroot"]).toString().trim();
  const version = /^rustc (\d+\.\d+\.\d+)/.exec(run("rustc", ["--version"]).toString())?.[1];
  requireCheck(version, "Unknown Rust toolchain version");
  const rust = join(sysroot, "share", "doc", "rust");
  const rustLicenses = join(files, "rust-" + version);
  mkdirSync(join(rustLicenses, "licenses"), { recursive: true, mode: 0o755 });
  copyFileSync(join(rust, "COPYRIGHT-library.html"), join(rustLicenses, "COPYRIGHT-library.html"));
  for (const file of readdirSync(join(rust, "licenses"))) {
    copyFileSync(join(rust, "licenses", file), join(rustLicenses, "licenses", file));
  }
  writeFileSync(join(directory, "THIRD-PARTY-NOTICES.md"), notices.join("\n") + "\n", { flag: "wx" });
}

function buildPackage(output: string, platform: keyof typeof targets, edition: Edition) {
  const target = targets[platform];
  const executable = editions[edition];
  const release = version(edition);
  const mac = platform === "darwin";
  const expectedHost = mac ? "darwin:arm64" : "linux:" + (platform === "amd64" ? "x64" : "arm64");
  requireCheck(process.platform + ":" + process.arch === expectedHost, "Wrong release runner platform");
  cargo(["test", "--workspace", "--target", target], edition);
  const substitutions = [[resolve(edition), "/source/" + edition], [homedir(), "/build-home"]] as const;
  const rustFlags = substitutions.map(([from, to]) => "--remap-path-prefix=" + from + "=" + to);
  const cFlags = substitutions.map(([from, to]) => JSON.stringify("-ffile-prefix-map=" + from + "=" + to)).join(" ");
  execFileSync("cargo", ["build", "--release", "--package", executable, "--target", target, "--locked", "--offline"], {
    cwd: edition,
    env: { ...process.env, CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f"), CC_SHELL_ESCAPED_FLAGS: "1",
      CFLAGS: [process.env.CFLAGS, cFlags].filter(Boolean).join(" ") },
    stdio: "inherit",
  });
  const directory = mkdtempSync(join(tmpdir(), "tokenmetry-release-"));
  try {
    chmodSync(directory, 0o755);
    const documentation = mac ? directory : join(directory, "usr", "share", "doc", executable);
    const binary = mac ? join(directory, executable) : join(directory, "usr", "bin", executable);
    mkdirSync(documentation, { recursive: true });
    mkdirSync(dirname(binary), { recursive: true });
    copyFileSync(join(edition, "target", target, "release", executable), binary);
    chmodSync(binary, 0o755);
    // Rust can finish a macOS build after warning that its bundled strip tool failed.
    if (mac) run("/usr/bin/strip", ["-S", "-x", binary]);
    requireCheck(run(binary, ["--version"]).toString().trim() === executable + " " + release, "Wrong packaged binary version");
    for (const name of ["LICENSE", "NOTICE", "README.md"]) copyFileSync(join(edition, name), join(documentation, name));
    if (edition === "client") copyFileSync(join(edition, "agent.example.toml"), join(documentation, "agent.example.toml"));
    addNotices(documentation, edition, target);
    if (mac) {
      const archive = run("tar", ["--format", "ustar", "--uid", "0", "--gid", "0", "--uname", "root",
        "--gname", "root", "-cf", "-", "."], directory);
      writeFileSync(join(output, executable + "-" + target + ".tar.gz"), run("gzip", ["-n", "-9"], undefined, archive), { flag: "wx" });
    } else {
      const debian = join(directory, "DEBIAN");
      mkdirSync(debian);
      // reqwest 0.13 verifies TLS with the platform trust store on Linux.
      const dependencies = "libc6 (>= 2.36), libgcc-s1" + (edition === "client" ? ", ca-certificates" : "");
      writeFileSync(join(debian, "control"), [
        "Package: " + executable, "Version: " + release, "Architecture: " + platform, "Section: utils",
        "Priority: optional", "Depends: " + dependencies, "Maintainer: Herakles Analytics AB",
        "Homepage: https://tokenmetry.eu", "Description: Tokenmetry " + edition + " for developer-tool usage", "",
      ].join("\n"));
      const copyright = Buffer.concat([
        Buffer.from("Package: " + executable + "\n\nSee THIRD-PARTY-NOTICES.md and third-party-licenses/.\n\n"),
        readFileSync(join(documentation, "LICENSE")),
      ]);
      writeFileSync(join(documentation, "copyright"), copyright);
      run("dpkg-deb", ["--root-owner-group", "-Zgzip", "--build", directory,
        join(output, executable + "_" + release + "_" + platform + ".deb")]);
    }
  } finally {
    rmSync(directory, { recursive: true });
  }
}

function writeManifest(directory: string) {
  const expected = Object.entries(editions).flatMap(([edition, executable]) => [
    "tokenmetry-" + edition + "-source.tar.gz",
    executable + "-" + targets.darwin + ".tar.gz",
    ...["arm64", "amd64"].map((arch) => executable + "_" + version(edition as Edition) + "_" + arch + ".deb"),
  ]).sort();
  requireCheck(JSON.stringify(readdirSync(directory).sort()) === JSON.stringify(expected), "Unexpected release asset inventory");
  const manifest = expected.map((name) => {
    const file = join(directory, name);
    requireCheck(lstatSync(file).isFile(), "Release assets must be regular files");
    return hash(readFileSync(file)) + "  " + name + "\n";
  }).join("");
  writeFileSync(join(directory, "SHA256SUMS"), manifest, { flag: "wx" });
}

function sourceArchives(output: string) {
  for (const edition of Object.keys(editions)) {
    const prefix = "tokenmetry-" + edition;
    const archive = run("git", ["archive", "--format=tar", "--prefix=" + prefix + "/", "HEAD:" + edition]);
    writeFileSync(join(output, prefix + "-source.tar.gz"), run("gzip", ["-n", "-9"], undefined, archive), { flag: "wx" });
  }
}

function collectPackages(parts: string, output: string) {
  for (const part of readdirSync(parts, { withFileTypes: true })) {
    requireCheck(part.isDirectory(), "Unexpected release artifact layout");
    const directory = join(parts, part.name);
    for (const file of readdirSync(directory, { withFileTypes: true })) {
      requireCheck(file.isFile() && /^[a-z0-9][a-z0-9._-]*\.(?:deb|tar\.gz)$/.test(file.name),
        "Unexpected file in release build artifact");
      copyFileSync(join(directory, file.name), join(output, file.name), constants.COPYFILE_EXCL);
    }
  }
}

function checkReleaseTag() {
  const { GITHUB_REPOSITORY, GITHUB_REF, APPROVED_COMMIT } = process.env;
  requireCheck(GITHUB_REPOSITORY === "herakles-analytics/tokenmetry", "Attestation is restricted to the public Tokenmetry repository");
  requireCheck(GITHUB_REF === "refs/tags/tokenmetry-v" + version("client"), "Use the release tag matching the client version");
  requireCheck(APPROVED_COMMIT && /^[a-f0-9]{40}$/.test(APPROVED_COMMIT), "Specify the full approved public commit");
  const head = run("git", ["rev-parse", "HEAD"]).toString().trim();
  const tag = run("git", ["rev-parse", "--verify", GITHUB_REF + "^{commit}"]).toString().trim();
  requireCheck(tag === head && head === APPROVED_COMMIT, "The release tag does not identify the approved checkout");
  run("git", ["merge-base", "--is-ancestor", head, "refs/remotes/origin/master"]);
}

const [command, destination, platform] = process.argv.slice(2);
if (command === "authorize") {
  checkReleaseTag();
} else {
  requireCheck(destination, "An asset directory is required");
  const output = resolve(destination);
  mkdirSync(output);
  if (command === "assemble") {
    requireCheck(platform, "An input artifacts directory is required");
    sourceArchives(output);
    collectPackages(resolve(platform), output);
    writeManifest(output);
  } else {
    requireCheck(command === "build" && (platform === "darwin" || platform === "arm64" || platform === "amd64"), "Invalid release build");
    for (const edition of ["client", "server"] as const) buildPackage(output, platform, edition);
  }
}
