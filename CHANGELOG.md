# Changelog

## Unreleased

### Relay defaults

- Changed `relay` default `--stage-timeout` from 900 s to 2400 s.

## 2026-05-14

### AutoResearch Structured Run Detail

- Promoted AutoResearch run detail to a structured Summary-first view with overview stats, iteration cards, filtered timeline, and Debug tab.
- Added structured AutoResearch runtime events for phases, tool activity, metrics, reflection, provider failures, and iteration outcomes.
- Enriched persisted iteration records with narrative summaries, execution command details, parsed metrics, reflection summaries, and recovery actions.
- Added component tests for the new run detail rendering, timeline filtering, collapsed thinking/tool output blocks, and Debug-tab copy behavior.