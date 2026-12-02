# Orchestrator

The orchestrator sits behind the existing gateway. It does not open a port, discover peers, or replace `/v1/chat/completions`.

Automatic is the default. A short, low-risk prompt stays on the streaming path. A prompt that looks like code, architecture, research, security review, or a high-risk change becomes a workflow. Direct mode always uses the existing chat or agent-tool path. Swarm and Consensus always plan a workflow. Resource-saver plans a shorter graph and prefers a smaller model.

The console mode control calls `POST /orchestrator/tasks` for every mode except Direct. With agent tools on, planner, coder, and the other tool-capable roles use the same interactive loop as Direct. Judges, the synthesizer, and the supervisor stay text-only and receive the tool evidence in the prompt.

## What a workflow does

Planning is local. It does not spend a GPU to decide the graph. The graph uses only the roles the task needs, from this set: planner, architect, coder, research, analyst, security, debugging, testing, documentation, judge, synthesizer, supervisor.

Independent nodes in one wave run together, up to `max_parallel`. If the GPUs cannot hold the wave, the nodes run one at a time. A node that does not fit any card fails with a VRAM margin error instead of being placed anyway.

Each node calls the existing router, then the existing load broker, then LM Studio. The recorded GPU index is the scheduler's admission decision. LM Studio is not given a device index.

Failover walks a smaller quantization of the same family, then another healthy model. A model already tried is not tried again. The substitution is stored on the node as `substituted_from`.

## Judges

Correctness, security, and architecture are the primary judges. Quality is advisory. A high-impact or consensus-mode task asks them for a structured verdict: `PASS`, `FAIL`, `CONDITIONAL`, or `UNCERTAIN`.

Approval needs `min_judge_passes` primary PASS verdicts (default 2) and no primary FAIL. A security FAIL is a veto. One reassessment round is allowed. After that the result is escalated and marked uncertain or conditional. The console shows the verdict and whether it was automatic.

## Circuit breakers

Breakers are per workflow, model, and agent. States are closed, open, and half-open. A half-open breaker allows one trial after `breaker_cooldown_secs`.

The execution path enforces token budget, turn budget, wall-clock timeout, repetition, delegation depth, and retry count. A GPU at or above `temp_limit_celsius` stops taking new work and resumes only after it falls to `temp_resume_celsius`. Power is checked only when `power_limit_watts` is above 0 and the probe reported a reading. One hot GPU does not restart the daemon.

A partial generation is not retried. Cancel is checked between steps.

## Checkpoints

Finished workflows are written to the `workflows` table in the existing SQLite database. `resume` loads that JSON and skips nodes that already completed. New databases set `busy_timeout` from `schema.sql`.

## Upgrade

An existing `lm-swarm.toml` with no `[orchestrator]` table keeps the defaults in `docs/CONFIG.md`. Restart the daemon after upgrading the binary. The gateway address, model aliases, and node trust store stay as they are.
