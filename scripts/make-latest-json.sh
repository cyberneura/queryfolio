#!/usr/bin/env bash
# Writes the latest.json that Check for Updates reads to stdout. The publish job in release.yml
# calls it with the update files downloaded from the draft (each with <name>.sig next to it).
#
#   scripts/make-latest-json.sh <version> <download-base-url> <tauri.conf.json> <macOS .app.tar.gz> <Windows -setup.exe>
#
# Each update's URL is <download-base-url>/<file name>. On macOS the one universal file is listed
# for both aarch64 and x86_64 (the plugin looks only at the key for its own arch).
#
# Before writing, each .sig is verified against its file with plugins.updater.pubkey from
# tauri.conf.json. If the signing private key does not match the public key built into the app,
# tauri-cli only warns and the build passes. Once such a version is published, everyone who
# installs it fails the signature check on every later update.
#
# tauri-action's includeUpdaterJson is not used: each matrix leg reads the draft's latest.json,
# adds to it and uploads it again (no lock), so when two legs finish at about the same time one
# platform is lost.
set -euo pipefail

if [ $# -ne 5 ]; then
  echo "Usage: $0 <version> <download-base-url> <tauri.conf.json> <macOS .app.tar.gz> <Windows -setup.exe>" >&2
  exit 1
fi

node - "$@" <<'NODE'
const crypto = require("crypto");
const fs = require("fs");
const path = require("path");
const [version, base, confPath, macFile, winFile] = process.argv.slice(2);

// The plugin reads base64 strictly (padding required, no newlines). Node's decoder is lenient,
// so only the canonical form, which encodes back to the same string, is accepted
const strictBase64 = (b64, what) => {
  const bytes = Buffer.from(b64, "base64");
  if (b64.length === 0 || bytes.toString("base64") !== b64) throw new Error(`${what} is not canonical base64`);
  return bytes;
};

// Tauri passes minisign keys and signatures around as the whole text encoded in base64
const lines = (b64, what) => {
  const text = strictBase64(b64, what).toString("utf8");
  const out = text.replace(/\r/g, "").split("\n").filter((l) => l.length > 0);
  if (!out[0] || !out[0].startsWith("untrusted comment:")) throw new Error(`${what} is not a minisign box`);
  return out;
};

const pubkey = JSON.parse(fs.readFileSync(confPath, "utf8"))?.plugins?.updater?.pubkey;
if (typeof pubkey !== "string") throw new Error(`${confPath} has no plugins.updater.pubkey`);
// Public key: "Ed" (2) + key id (8) + Ed25519 public key (32)
const pk = strictBase64(lines(pubkey.trim(), "plugins.updater.pubkey")[1] ?? "", "the pubkey's key line");
if (pk.length !== 42 || pk.subarray(0, 2).toString() !== "Ed") {
  throw new Error("plugins.updater.pubkey is not a minisign Ed25519 public key");
}
const keyId = pk.subarray(2, 10);
const publicKey = crypto.createPublicKey({
  key: Buffer.concat([Buffer.from("302a300506032b6570032100", "hex"), pk.subarray(10)]),
  format: "der",
  type: "spki",
});

const entry = (file, suffix) => {
  const name = path.basename(file);
  if (!name.endsWith(suffix)) throw new Error(`${file} is not a ${suffix} file`);
  const signature = fs.readFileSync(`${file}.sig`, "utf8").trim();
  const [, sigLine, trustedLine, globalLine] = lines(signature, `${name}.sig`);
  // Signature: algorithm (2; "ED" prehashes with BLAKE2b-512) + key id (8) + Ed25519 signature (64)
  const sig = strictBase64(sigLine ?? "", `${name}.sig's signature line`);
  if (sig.length !== 74) throw new Error(`${name}.sig has no valid signature line`);
  const algorithm = sig.subarray(0, 2).toString();
  if (!sig.subarray(2, 10).equals(keyId)) {
    throw new Error(
      `${name} is signed with key ${sig.subarray(2, 10).toString("hex")}, ` +
        `but plugins.updater.pubkey is key ${keyId.toString("hex")}`,
    );
  }
  const data = fs.readFileSync(file);
  const message =
    algorithm === "ED" ? crypto.createHash("blake2b512").update(data).digest()
    : algorithm === "Ed" ? data
    : null;
  if (!message) throw new Error(`${name}.sig uses an unknown algorithm ${algorithm}`);
  if (!crypto.verify(null, message, publicKey, sig.subarray(10))) {
    throw new Error(`${name}.sig does not verify against ${name}`);
  }
  // The plugin also checks the signature over the trusted comment, so check it here too
  if (!trustedLine?.startsWith("trusted comment: ") || !globalLine) {
    throw new Error(`${name}.sig has no trusted comment`);
  }
  const trusted = Buffer.from(trustedLine.slice("trusted comment: ".length));
  const global = strictBase64(globalLine, `${name}.sig's global signature line`);
  if (!crypto.verify(null, Buffer.concat([sig.subarray(10), trusted]), publicKey, global)) {
    throw new Error(`${name}.sig: the trusted comment signature does not verify`);
  }
  // The plugin refuses the update if the trusted comment's version: differs from latest.json's
  // version, and with requireSignedVersion also when there is none (tauri-cli's bundler adds it
  // from 2.11.5)
  const signedVersion = trusted
    .toString("utf8")
    .split("\t")
    .find((field) => field.startsWith("version:"))
    ?.slice("version:".length);
  if (signedVersion === undefined) throw new Error(`${name} has no version in its trusted comment`);
  if (signedVersion.replace(/^v+/, "") !== version.replace(/^v+/, "")) {
    throw new Error(`${name} was signed for version ${signedVersion}, not ${version}`);
  }
  return { signature, url: `${base.replace(/\/+$/, "")}/${encodeURIComponent(name)}` };
};

const mac = entry(macFile, ".app.tar.gz");
const win = entry(winFile, "-setup.exe");
const manifest = {
  version,
  pub_date: new Date().toISOString(),
  platforms: {
    "darwin-aarch64": mac,
    "darwin-x86_64": mac,
    "windows-x86_64": win,
  },
};
process.stdout.write(JSON.stringify(manifest, null, 2) + "\n");
NODE
