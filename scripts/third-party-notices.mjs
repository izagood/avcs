// Collects the license texts of everything that is linked into a release executable.
//
//   node scripts/third-party-notices.mjs <package> <target> <directory>
//
// Writes two files into the directory:
//   THIRD-PARTY-NOTICES.txt   the crates that <package> links on <target>, each with every license,
//                             copyright and notice file that its source has
//   RUST-STD-COPYRIGHT.html   the notices of the Rust standard library, as its toolchain ships them
//
// They are made from Cargo.lock whenever an archive is packed, so they cannot get out of date. It
// fails if a crate has a license that is not accepted below, or no license file. Somebody has to
// look at that crate then, before it can be in a release.
import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, dirname, join, relative, sep } from "node:path";

// Licenses that only ask for their text and notices to come with the executable.
const ACCEPTED = new Set([
  "Apache-2.0",
  "Apache-2.0 WITH LLVM-exception",
  "BSD-2-Clause",
  "BSD-3-Clause",
  "CDLA-Permissive-2.0",
  "ISC",
  "MIT",
  "Unicode-3.0",
  "Zlib",
]);
const LICENSE_FILE = /^(licen[cs]e|copying|copyright|notice|unlicense|authors|patents)/i;
const RULE = "=".repeat(80);

const [pkg, target, out] = process.argv.slice(2);
if (!out) throw new Error("usage: third-party-notices.mjs <package> <target> <directory>");

const run = (command, ...args) =>
  execFileSync(command, args, { encoding: "utf8", maxBuffer: 1 << 28, stdio: ["ignore", "pipe", "inherit"] });

/** Whether an SPDX expression can be met with accepted licenses only. */
function accepted(expression) {
  const tokens = expression.replaceAll("/", " OR ").match(/[()]|[^\s()]+/g) ?? [];
  const either = () => {
    let ok = both();
    while (tokens[0] === "OR") {
      tokens.shift();
      ok = both() || ok;
    }
    return ok;
  };
  const both = () => {
    let ok = one();
    while (tokens[0] === "AND") {
      tokens.shift();
      ok = one() && ok;
    }
    return ok;
  };
  const one = () => {
    let id = tokens.shift();
    if (id === "(") {
      const ok = either();
      return tokens.shift() === ")" && ok;
    }
    if (tokens[0] === "WITH") id += ` ${tokens.shift()} ${tokens.shift()}`;
    return ACCEPTED.has(id);
  };
  return either() && tokens.length === 0;
}

function licenseFiles(directory) {
  return readdirSync(directory, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile() && LICENSE_FILE.test(entry.name))
    .map((entry) => join(entry.parentPath, entry.name));
}

/** The files of a crate. One in a git repository may have them at the root of the repository. */
function filesOf(crate) {
  let directory = dirname(crate.manifest_path);
  let files = licenseFiles(directory);
  while (files.length === 0 && crate.source.startsWith("git+") && !existsSync(join(directory, ".git"))) {
    directory = dirname(directory);
    files = readdirSync(directory).filter((name) => LICENSE_FILE.test(name)).map((name) => join(directory, name));
  }
  return files.map((path) => ({ name: relative(directory, path).split(sep).join("/"), text: readFileSync(path, "utf8") }));
}

// What is linked: no build scripts, procedural macros or tests, and only what this target needs.
const linked = new Set(
  run("cargo", "tree", "--locked", "-p", pkg, "--target", target, "-e", "normal,no-proc-macro", "--prefix", "none", "-f", "{p}")
    .split("\n")
    .filter(Boolean)
    .map((line) => line.split(" ").slice(0, 2).join(" ")),
);
const metadata = JSON.parse(run("cargo", "metadata", "--locked", "--format-version", "1"));
const found = metadata.packages.filter((crate) => linked.has(`${crate.name} v${crate.version}`));
if (linked.size === 0 || found.length !== linked.size) {
  throw new Error(`cargo tree has ${linked.size} crates, and cargo metadata has ${found.length} of them`);
}
// The crates of this repository have no source. LICENSE is in the archive for them.
const crates = found
  .filter((crate) => crate.source !== null)
  .sort((a, b) => (`${a.name} ${a.version}` < `${b.name} ${b.version}` ? -1 : 1));

const problems = [];
const texts = new Map();
for (const crate of crates) {
  const name = `${crate.name} ${crate.version}`;
  if (!accepted(crate.license ?? "")) problems.push(`${name}: the license "${crate.license}" is not accepted`);
  const files = filesOf(crate);
  if (!files.some((file) => /^(licen[cs]e|copying|unlicense)/i.test(basename(file.name)) && file.text.trim())) {
    problems.push(`${name}: it has no license file`);
  }
  for (const file of files) {
    const text = file.text.replaceAll("\r\n", "\n").replace(/^\s*\n|\s+$/g, "");
    if (!text) continue;
    texts.set(text, [...(texts.get(text) ?? []), `${name} (${file.name})`]);
  }
}
if (problems.length > 0) {
  for (const problem of problems) console.error(`${process.env.GITHUB_ACTIONS ? "::error::" : ""}${problem}`);
  process.exit(1);
}

mkdirSync(out, { recursive: true });
writeFileSync(
  join(out, "THIRD-PARTY-NOTICES.txt"),
  [
    `Third-party software in ${pkg} for ${target}`,
    "",
    "The executable contains the crates below. After the list come their license, copyright and",
    "notice files. Where a crate can be used under one of several licenses, all of them are here.",
    "The executable contains the Rust standard library too. RUST-STD-COPYRIGHT.html has its notices,",
    "for all platforms that it supports.",
    "",
    ...crates.map((crate) => `- ${crate.name} ${crate.version}: ${crate.license}${crate.repository ? `, ${crate.repository}` : ""}`),
    ...[...texts].flatMap(([text, users]) => ["", RULE, ...users, RULE, "", text]),
    "",
  ].join("\n"),
);
copyFileSync(
  join(run("rustc", "--print", "sysroot").trim(), "share/doc/rust/COPYRIGHT-library.html"),
  join(out, "RUST-STD-COPYRIGHT.html"),
);
console.log(`${pkg} for ${target}: ${crates.length} crates, ${texts.size} texts`);
