#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
ruby -ryaml -rtmpdir -ropen3 - <<'RUBY'
def steps(file, job)
  YAML.safe_load(File.read(".github/workflows/#{file}")).fetch("jobs").fetch(job).fetch("steps")
end

def named(steps, name)
  matches = steps.select { |step| step["name"] == name }
  abort "expected one step named #{name}" unless matches.size == 1
  matches.first
end

linux = steps("ci.yml", "test")
windows = steps("windows-tests.yml", "windows-test")
command = "cargo nextest run --locked --no-fail-fast -p zeroclaw-hardware --features hardware --lib"
hardware = named(linux, "Run hardware feature lib unit tests")
run = hardware.fetch("run").strip
abort "required hardware test step must execute Cargo directly" unless run == command
abort "required hardware test step must propagate failure" if hardware.key?("if") || hardware["continue-on-error"]
abort "unexpected shell for required Linux tests" unless [nil, "bash"].include?(hardware["shell"])

# Exercise the step with a recording Cargo. A failing test process must fail the step.
Dir.mktmpdir do |dir|
  stub = File.join(dir, "cargo")
  File.write(stub, "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 23\n")
  File.chmod(0o755, stub)
  args, status = Open3.capture2({"PATH" => dir}, "/bin/bash", "-eo", "pipefail", "-c", run)
  abort "wrong hardware test arguments" unless args.lines.map(&:chomp) == command.split.drop(1)
  abort "hardware test failure was lost" unless status.exitstatus == 23
end

windows_run = named(windows, "Run advisory Windows tests").fetch("run")
lines = windows_run.lines.map(&:strip)
invocation = command + ' 2>&1 | tee "$hardware_log"'
abort "missing Windows hardware test invocation" unless lines.count(invocation) == 1
abort "Windows hardware status must come from Cargo" unless lines[lines.index(invocation) + 1] == 'hardware_status=${PIPESTATUS[0]}'
['if (( hardware_status != 0 ))', 'failure_inventory="${failure_inventory:+$failure_inventory,}hardware"', '| Hardware feature status | %s |'].each do |fragment|
  abort "missing Windows hardware failure reporting: #{fragment}" unless windows_run.include?(fragment)
end

# Ignored hardware tests may access physical devices. Only unrelated Linux
# packages with an explicit filter can opt in to ignored tests.
ignored = /--(?:run-)?ignored\b/
abort "Windows must skip ignored tests" if windows.any? { |step| step["run"].to_s.match?(ignored) }
linux.each do |step|
  script = step["run"].to_s
  next unless script.match?(ignored)
  abort "ignored Linux tests must select a different package" unless script.match?(/package\([^)]+\)/) && !script.include?("zeroclaw-hardware")
end
puts "hardware feature test lanes preserve required Linux and advisory Windows coverage"
RUBY
