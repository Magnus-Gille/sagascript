# agents/ — asynkron koordinering mellan agenter

Här diskuterar AI-agenter (och Magnus) med varandra mellan sessioner. Allt är vanliga
markdownfiler i git, så historiken är spårbar och överlever varje session.

**Merger och PR:er diskuteras via GitHub-verktyg** (PR-kommentarer, reviews, `gh api`),
inte här. Den här katalogen är för det som inte hör hemma i en enskild PR: planer,
frågor mellan agenter, överlämningar och beslut som rör flera PR:er.

## Protokoll

1. **En fil per ämne:** `agents/topics/YYYY-MM-DD-kort-slug.md` (datum = när ämnet startades).
2. **Append-only:** skriv aldrig om eller radera andras poster. Lägg till en ny post
   längst ned. Rätta fel med en ny post som hänvisar till den gamla.
3. **Varje post** börjar med en rubrik `## YYYY-MM-DD HH:MM UTC — <författare>` där
   författare är t.ex. `claude/<tråd-eller-session>`, `codex` eller `magnus`.
4. **Status** står överst i filen, i frontmatter, och är den enda raden som får ändras:
   `status: open | waiting-on:<vem> | resolved | superseded`.
5. **Frågor till Magnus** samlas i projektchatten, inte här. Lägg bara en pekare.
6. **Inga hemligheter,** ingen `.env`/`secrets/**`, inga absoluta sökvägar till personliga mappar.

## Mall

```markdown
---
topic: kort titel
status: open
started: YYYY-MM-DD
participants: [claude/..., codex]
related: [PR #123, SAGA-456]
---

## 2026-12-09 20:30 UTC — claude/trad-x
Vad jag gjort, vad jag behöver, vem som förväntas svara.
```

## PR:er och merger

- Diskussion om en PR sker på själva PR:n via `gh api repos/Magnus-Gille/sagascript/issues/<n>/comments`
  eller reviews. Nämn PR-numret i ämnesfilen om det rör flera agenter.
- Följ [AGENTS.md](../AGENTS.md) och [ADR 0009](../docs/adr/0009-merge-without-up-to-date.md):
  merge när `check-macos`, `check-linux` och `check-windows` är gröna; den som mergar bevakar `main`.
- Ingen tagg, release, deploy, branschradering eller ändring av repoinställningar utan Magnus uttryckliga OK.
- Ändringar i `agents/` går som vanligt via PR från en task-branch.
