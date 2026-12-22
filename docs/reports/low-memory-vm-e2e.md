# PicoHermes reference test VM live e2e report

- **PASS** — one-shot run answer — events oom_kill 0
- **PASS** — one-shot cgroup peak < 32MiB, 0 OOM — peak=3887104
- **PASS** — sessions list contains e2e-run — e2e-run	turns=2	last=2026-12-21T13:25:28Z
telegram	turns=3	last=2026-12-21T13:06:38Z
telegram-1797858415-3952	turns=1	la
- **PASS** — idle daemon RSS <= 10240 KiB — rss_max=2928 kB
- **PASS** — idle daemon cgroup peak <= 32MiB — peak=4022272
- **PASS** — MemAvailable min >= 8192 kB — min=12092 kB
- **PASS** — daemon up, telegram polling — cgroup=/sys/fs/cgroup/pico-func procs=7366 7367 
MemAvailable: 16748 kB
- **PASS** — owner message gets model reply — Mock build-host answer: hello e2e
- **PASS** — unauthorized sender -> no model call, no reply — delta=0
- **PASS** — write approval: prompt nonce, not written before, written after /approve — nonce=afe8c90f.. file='approved e2e content'
- **PASS** — /deny refuses write, file absent — approval 7fb3ed7cfab8bd13b57ff807eea682e40d83dd0510d9227fc054aba748ffeeb7 denied
- **PASS** — command /status — PicoHermes state=running model_turns=enabled telegram=configured hosts=lab active_turn=false queued=
- **PASS** — command /help — PicoHermes commands: /status /cancel /new /resume [id] /help
- **PASS** — command /new — new session: telegram-1797859859-7367
- **PASS** — provider 500 -> bounded error reply (3 attempts) — attempts=3 reply=model transient error after 3 attempt(s) (2 retries): HTTP 5
- **PASS** — /status still served after provider error — PicoHermes state=running model_turns=enabled telegram=configured hosts=lab activ
- **PASS** — Host-monitoring API outage -> OPENED alert with timestamps, 0 model calls — delta=0 - 1797859950: PICOHERMES OPENED incident=inc:test:api:1797859950 host=test alias=lab check=api severity=warning | opened_at=1797859950 detected_at=1797859950 la
- **PASS** — recovery -> RESOLVED alert, monitor Healthy — - 1797860010: PICOHERMES RESOLVED incident=inc:test:api:1797859950 host=test alias=lab check=api severity=warning | opened_at=1797859950 detected_at=1797859950 
- **FAIL** — daemon SIGTERM clean, cgroup peak <= 32MiB, 0 OOM, no leftover procs — peak=4153344
- **PASS** — durable session/monitor/status/workspace artifacts present — memories monitor-lab.json outbox.jsonl scheduler-state.json sessions status.json telegram-state.json approved e2e content