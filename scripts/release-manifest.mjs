#!/usr/bin/env node
// Writes the updater manifest for one release to stdout.
//
//   node scripts/release-manifest.mjs <version> <assets-dir> <base-url>
//
// <assets-dir> holds the signed update bundles the release job packages (packaging/README.md):
// `StreamGG.app.tar.gz` (+ `.sig`) from macOS and `<name>_<version>_x64-setup.exe` (+ `.sig`)
// from Windows. <base-url> is where those files are downloaded from. The notes are the version's
// section of CHANGELOG.md, as plain text.
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import process from "node:process";

const [version, dir, baseUrl] = process.argv.slice(2);
if (!version || !dir || !baseUrl) {
  console.error("usage: release-manifest.mjs <version> <assets-dir> <base-url>");
  process.exit(2);
}

const files = readdirSync(dir);
// The updater validates every platform entry, so a release without both bundles must not publish.
const platform = (key, matches) => {
  const name = files.find((file) => matches(file) && !file.endsWith(".sig"));
  if (!name || !files.includes(`${name}.sig`)) {
    throw new Error(`${key}: no signed update bundle in ${dir}`);
  }
  return [
    key,
    {
      url: `${baseUrl.replace(/\/$/, "")}/${encodeURIComponent(name)}`,
      signature: readFileSync(join(dir, `${name}.sig`), "utf8").trim(),
    },
  ];
};

const changelog = readFileSync(new URL("../CHANGELOG.md", import.meta.url), "utf8");
const section = changelog.split(/^## /m).find((part) => part.startsWith(`[${version}]`));
if (!section) throw new Error(`CHANGELOG.md has no section for ${version}`);
const notes = section.split("\n").slice(1).join("\n").trim();

const manifest = {
  version,
  notes,
  pub_date: new Date().toISOString().replace(/\.\d+Z$/, "Z"),
  platforms: Object.fromEntries([
    platform("darwin-aarch64", (file) => file.endsWith(".app.tar.gz")),
    platform("windows-x86_64", (file) => file.endsWith(`_${version}_x64-setup.exe`)),
  ]),
};
process.stdout.write(`${JSON.stringify(manifest, null, 2)}\n`);
