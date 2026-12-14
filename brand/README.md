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

## Palette

Graphite, monochrome. Only burn, synced and warnings carry colour.

| Token | Light | Dark |
| --- | --- | --- |
| Ink | `#0b0b0d` | `#ffffff` |
| Muted mark quarter | `#9a9aa1` | `#6e6e76` |
| Canvas | `#ffffff` | `#0b0b0d` |
| Surface | `#ffffff` | `#17171a` |
| Muted text | `#5f5f66` | `#a5a5ad` |
| Hairline | `rgba(11,11,13,.10)` | `rgba(255,255,255,.10)` |
| Burn | `#b3261e` | `#ff6b63` |
| Synced | `#1a7f37` | `#4ade80` |
| Warning | `#8a5300` | `#f5b544` |

Primary actions are ink on light and white on dark. There is no blue in the brand.

The muted quarter (`#9a9aa1` on white, `#6e6e76` on dark) is a decorative logo colour. Logos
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
