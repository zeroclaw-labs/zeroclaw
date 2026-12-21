#!/usr/bin/env bash
set -euo pipefail

# Fails when a .github/labeler.yml glob or a .github/CODEOWNERS pattern matches
# no tracked file. Uses the matcher pinned by path_labeler_matrix.test.sh; the
# self-test keeps the two pins equal.
# Usage: dead_path_rules_gate.sh [repo-root]
readonly MINIMATCH_VERSION='10.2.5'
readonly JS_YAML_VERSION='5.1.0'

repo_root="${1:-$(git rev-parse --show-toplevel)}"
tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT

npm install --prefix "$tmp_dir" --no-save --ignore-scripts --package-lock=false \
  "minimatch@${MINIMATCH_VERSION}" "js-yaml@${JS_YAML_VERSION}" >/dev/null

REPO_ROOT="$repo_root" NODE_PATH="$tmp_dir/node_modules" node <<'NODE'
const fs = require('node:fs');
const path = require('node:path');
const { execFileSync } = require('node:child_process');
const yaml = require('js-yaml');
const { Minimatch } = require('minimatch');

// Rules allowed to match nothing: the docs label mirrors the docs-like file
// set in scripts/github/pr_size_label.py, which includes these two. The
// self-test passes its own list in DEAD_PATH_RULES_ALLOWED.
const ALLOWED = process.env.DEAD_PATH_RULES_ALLOWED?.split('\n')
  ?? ['.github/labeler.yml docs: **/*.mdx', '.github/labeler.yml docs: LICENSE'];

const root = process.env.REPO_ROOT;
const read = (rel) => fs.readFileSync(path.join(root, rel), 'utf8');
const files = execFileSync('git', ['-C', root, 'ls-files', '-z'], { encoding: 'utf8' })
  .split('\0')
  .filter(Boolean);

// Globs under changed-files at any depth of a label, so any/all groups count;
// branch rules and scalar options hold none.
const globsIn = (node) => Array.isArray(node) ? node.flatMap(globsIn)
  : node && typeof node === 'object'
    ? Object.entries(node).flatMap(([key, value]) => key === 'changed-files'
      ? [value].flat().flatMap((rule) => Object.values(rule).flat())
      : globsIn(value))
    : [];
const rules = [];
for (const [label, config] of Object.entries(yaml.load(read('.github/labeler.yml')))) {
  for (const glob of globsIn(config)) rules.push({ id: `.github/labeler.yml ${label}: ${glob}`, globs: [glob] });
}
// CODEOWNERS: a slash before the end anchors a pattern at the root, otherwise
// it matches at any depth; a trailing slash matches only inside a directory,
// a trailing /* only direct children, and [ ] ranges are not supported.
for (const line of read('.github/CODEOWNERS').split('\n')) {
  const pattern = line.trim().split(/\s+/)[0];
  if (!pattern || pattern.startsWith('#')) continue;
  const bare = pattern.replace(/\/$/, '');
  const base = bare.includes('/') ? bare.replace(/^\//, '') : `**/${bare}`;
  const globs = pattern.includes('[') ? []
    : pattern.endsWith('/') ? [`${base}/**`] : pattern.endsWith('/*') ? [base] : [base, `${base}/**`];
  rules.push({ id: `.github/CODEOWNERS: ${pattern}`, globs });
}

const isDead = (rule) => {
  const matchers = rule.globs.map((glob) => new Minimatch(glob, { dot: true }));
  return !files.some((file) => matchers.some((matcher) => matcher.match(file)));
};
const deadIds = new Set(rules.filter(isDead).map((rule) => rule.id));
const errors = [
  ...[...deadIds].filter((id) => !ALLOWED.includes(id)).map((id) => `${id} matches no tracked file. Fix or delete the rule, or, if it is dead on purpose, add '${id}' to ALLOWED in scripts/ci/dead_path_rules_gate.sh.`),
  ...ALLOWED.filter((id) => !deadIds.has(id)).map((id) => `${id} is allowlisted as dead but now matches a file or is gone. Remove it from ALLOWED in scripts/ci/dead_path_rules_gate.sh.`),
];
errors.forEach((error) => console.log(`::error::${error}`));
if (errors.length) process.exit(1);
console.log(`Dead path rules gate passed: ${rules.length} rules checked, ${ALLOWED.length} allowlisted.`);
NODE
