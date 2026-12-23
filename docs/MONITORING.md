# Native resource monitoring

`picochili status --json --config <config.toml>` reports `resource_metrics`
when the daemon is running. Telegram `/status` and the model's read-only
`status` tool report process RSS (`VmRSS`), process high-water RSS (`VmHWM`),
`MemAvailable`, CPU time, uptime, active child runs, and retained-session
provider usage. The model tool reads procfs from inside PicoChili; it does
**not** need read access to `data_dir/status.json` or `/proc` via the agent's
workspace. Nothing polls in the background. Values that cannot be observed are
`null` / `unavailable`, never fabricated zero.

- RSS/peak are for the PicoChili **process**, not the remote model. An
  OpenRouter-hosted LLM runs remotely; its RAM is not included in local RSS.
- `system_mem_available_kib` is the kernel's `/proc/meminfo` view, which may
  include RAM outside a container's cgroup. It is not a guarantee of available
  RAM within a cgroup, nor a replacement for the 64 MiB QEMU gate.
- CPU time comes from `/proc/<pid>/task/*/schedstat` and sums live threads
  (up to 256). Exited threads are not recoverable there;
  `cpu_percent_lifetime` is therefore only an indicative average, not an
  instantaneous utilization sample. Unavailable kernel fields remain null.
- `active_subagents` counts durable `running`/`blocked` records (up to the
  64-run store cap), not every OS process. The model and `/status` only see
  records matching their owner and session; the local CLI sees the operator's
  aggregate. Invalid records make the count unavailable, not zero.
- `token_usage` includes **main daemon turns only**, not subagent API calls.
  The agent tool and `/status` report only their current session; the local
  operator CLI aggregates up to 64 retained session-control records. Provider
  calls without a usage report remain visible as `unreported_calls`. The
  partial cost estimate only covers calls with configured input/output token
  prices; it is **not** a provider invoice. One-shot turns outside the daemon
  may have no persisted usage data. Old daemon snapshots without process
  start-tick identity cannot be used to attribute metrics to a PID.

On Linux the operator can cross-check with:

```sh
ps -C picochili -o pid,rss,vsz,%cpu,etime
grep -E 'VmRSS|VmHWM' /proc/$(pgrep -n picochili)/status
```
