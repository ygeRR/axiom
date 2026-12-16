# Axiom Language Packs (`langs/`)

Axiom supports plug-and-play UTF-8 JSON language packs for its WebAssembly user interface. Contributors can translate Axiom into new languages **without installing Rust or rebuilding the binary** — drop a `<code.json>` file into `langs/` and click **Reload Language Packs** in **Settings → General**.

---

## File Format

Each language pack is named after its ISO 639-1 code (e.g., `en.json`, `tr.json`, `fr.json`, `de.json`):

```json
{
  "_meta": {
    "code": "fr",
    "name": "French",
    "nativeName": "Français",
    "direction": "ltr",
    "version": "1.0.0",
    "authors": ["Your Name"]
  },
  "strings": {
    "common.cancel": "Annuler",
    "common.save": "Enregistrer",
    "nav.dashboard": "Tableau de bord",
    "dashboard.unreadCount": "{count} non lus"
  }
}
```

### Guidelines
1. **Start from `en.json`**: Copy `langs/en.json` to `langs/<your-code>.json` and translate the values inside `"strings"`.
2. **Preserve `{placeholders}`**: Keep named placeholder tokens inside curly braces exact (e.g. `{count}`, `{active}`, `{queued}`).
3. **Automatic Fallback**: Any omitted key automatically falls back to `en.json`.
