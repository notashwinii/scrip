# Scrip brand

The mark is two quarter-discs turned away from each other across a small diagonal gap. The
primary quarter is ink (or white on dark); the second is the muted graphite.

| File | Use |
| --- | --- |
| `mark-light.svg` | The mark on light surfaces |
| `mark-dark.svg` | The mark on dark surfaces |
| `icon-dark.svg` | App icon: dark rounded tile (desktop, Android, favicon) |
| `icon-light.svg` | App icon for light placement, e.g. a light shelf or store listing |

In the interface the primary quarter follows `currentColor` and the second uses the muted
token, so one inline SVG adapts to both modes. The guest page builds the same two paths with
`document.createElementNS`.

## Colour

The mark stays graphite. The interface uses colour with meaning: graphite text on a white or
near-black canvas, with colour reserved for tiles, avatars, the primary action and semantic
states. There are no gradients and no rainbow UI.

Every value below is a token in `packages/ui/src/tokens.css`, shared by the app and the guest
page. All text pairs meet WCAG AA (4.5:1); the focus ring and semantic glyphs meet 3:1.
`apps/guest-web/src/contrast.test.ts` computes every ratio and fails if a token drops below AA.

### Accent: indigo

Indigo reads as trust, focus and intelligence, sits calmly next to graphite, and is distinct
from a generic web-link blue. It carries the primary interaction: send, Add device, the selected
filter chip, Load/Download and other primary card pills, the focus ring, text selection and the
guest transfer ring.

| Token | Light | Dark | Use |
| --- | --- | --- | --- |
| `--accent` | `#5e5ce6` | `#7d7aff` | Primary fill and focus ring |
| `--accent-hover` | `#4f4ddb` | `#8f8dff` | Fine-pointer hover |
| `--on-accent` | `#ffffff` | `#0b0b0d` | Text on the accent fill |
| `--selection` | `rgba(94,92,230,.22)` | `rgba(125,122,255,.30)` | Text selection |

White on the light indigo is **5.06:1**; near-black on the dark indigo is **5.71:1**.

### Content-kind tiles

Every card leads with one small tile: a soft tint with a saturated glyph, never a large
saturated area.

| Kind | Light tile | Light glyph | Dark tile | Dark glyph | Contrast |
| --- | --- | --- | --- | --- | --- |
| Link / web (blue) | `#e3f0ff` | `#0057b8` | `#10243d` | `#64b5ff` | 5.95 / 7.15 |
| Text / note (amber) | `#fff1d6` | `#8a5300` | `#3a2a0c` | `#ffb84d` | 5.67 / 8.06 |
| PDF / document (red-orange) | `#ffe6e2` | `#b3261e` | `#3d1715` | `#ff8a7a` | 5.50 / 6.88 |
| Image / video (pink-purple) | `#f6e6ff` | `#8e2bbf` | `#2f1738` | `#d99cff` | 5.44 / 7.80 |
| Code (teal-green) | `#dff5e6` | `#146c43` | `#0f2e1d` | `#5ee08a` | 5.63 / 8.75 |
| Archive (brown) | `#f2e9dc` | `#7a5a34` | `#2c2318` | `#cfae86` | 5.23 / 7.39 |
| Other (graphite) | `#ececef` | `#2b2b30` | `#26262a` | `#f2f2f4` | 11.95 / 13.48 |

### Avatars

A device or author gets a deterministic hue from a curated eight-colour set (indigo, blue,
teal, green, amber, orange, pink, purple) using 32-bit FNV-1a over the name. The same seed gets
the same hue in both apps. Each hue is a soft tint with saturated initials, and all avatar
pairs meet AA in both modes. "You" on the guest page always uses the accent avatar.

### Semantic states

| Meaning | Token | Light | Dark | Use |
| --- | --- | --- | --- | --- |
| Synced / success | `--ok` | `#1a7f37` | `#4ade80` | Status dot, "Synced" text |
| Warning | `--warn` | `#8a5300` | `#f5b544` | Spool warning, timer under 5 min, pinned glyph |
| Destructive / leaving | `--burn` | `#b3261e` | `#ff6b63` | Burn text, Leave, Close room, timer under 1 min |
| Destructive fill | `--burn-fill` | `#b3261e` | `#c8352c` | Confirm Burn button |

Light `--burn` on the card fill is **5.95:1** and dark is **6.36:1**. White on the filled Burn
button is **6.54:1** in light and **5.25:1** in dark.

### Surfaces and text

Surfaces are separated by fill and spacing only. There are no hairlines and no shadows.

| Token | Light | Dark |
| --- | --- | --- |
| Canvas | `#ffffff` | `#0b0b0d` |
| Card / composer / scratchpad | `#f4f4f6` | `#18181b` |
| Nested fill | `#ececf0` | `#202024` |
| Control (buttons, fields) | `#e7e7ec` | `#2a2a2f` |
| Popover / dialog | `#e8e8ee` | `#232327` |
| Ink | `#0b0b0d` | `#ffffff` |
| Muted text | `#5f5f66` | `#a5a5ad` |
| Faint text | `#67676e` | `#90909a` |

Muted text is **5.77:1** light and **7.24:1** dark on the card fill; faint text is **5.11:1** and
**5.60:1**.

The muted logo quarter (`#9a9aa1` on white, `#6e6e76` on dark) is a decorative logo colour. Logos
are exempt from WCAG text-contrast rules, so it keeps that value rather than being darkened to
meet 4.5:1.

## Geometry

View box `256`:

```text
M123,123H39A84,84 0 0 1 123,39Z
M133,133H217A84,84 0 0 1 133,217Z
```

The app icon scales the same construction into a 60-radius pair inside a rounded tile.

## Space and size

- Keep at least one quarter-radius (42 units in the 256 view box, about 16% of the mark's
  width) clear on every side.
- Minimum size is 16px for the mark. Below 24px, use the mark alone; do not pair it with the
  wordmark.
- The wordmark is set in the interface font at semibold weight with tight tracking. Do not
  redraw it.

## Don'ts

- Do not rotate, flip, skew, outline, or add a gradient to the mark.
- Do not close the gap between the quarters or move them onto one diagonal.
- Do not recolour the quarters with accent colours; they are ink and muted graphite only.
- Do not put the mark on a busy photo or a mid-tone that drops the muted quarter below 3:1.
- Do not stretch the lockup or change the wordmark's weight, case, or letter spacing.
