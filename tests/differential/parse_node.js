// Test-only helper for tests/test_differential.py: parses .env inputs with
// npm `dotenv` and prints what it read.
//
// Protocol: each line on stdin is a JSON array of base64-encoded inputs; for
// each such line, one line of JSON is printed on stdout: an array with one
// object per input,
//
//   {"<parser>/<encoding>": [[key_base64, value_base64], ...], ...}
//
// <parser> is "regex" (dotenv's default parser) or "fast" (its
// `{fast: true}` parser). <encoding> is how the bytes were decoded before
// parsing: "utf8" (what dotenv does by default) or "latin1" (one character
// per byte, so values map back to the exact input bytes). Keys and values are
// re-encoded with the same encoding, then base64-encoded.
"use strict";

const readline = require("readline");
const dotenv = require("dotenv");

const PARSERS = [
  ["regex", {}],
  ["fast", { fast: true }],
];
const ENCODINGS = ["utf8", "latin1"];

function parseAll(b64) {
  const buf = Buffer.from(b64, "base64");
  const out = {};
  for (const encoding of ENCODINGS) {
    const text = buf.toString(encoding);
    for (const [name, options] of PARSERS) {
      const parsed = dotenv.parse(text, options);
      out[`${name}/${encoding}`] = Object.entries(parsed).map(([k, v]) => [
        Buffer.from(k, encoding).toString("base64"),
        Buffer.from(v, encoding).toString("base64"),
      ]);
    }
  }
  return out;
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  if (line.trim() === "") return;
  process.stdout.write(JSON.stringify(JSON.parse(line).map(parseAll)) + "\n");
});
