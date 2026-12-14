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

The interface is monochrome: graphite text on a white or near-black canvas, with neutral fills
for cards, tiles, avatars, badges and buttons. One signal orange, `--accent`, is the only hue,
used sparingly the way Substack uses orange or Todoist uses red. There are no gradients and no
rainbow UI.

Every value below is a token in `packages/ui/src/tokens.css`, shared by the app and the guest
page. All text pairs meet WCAG AA (4.5:1); accent indicators meet 3:1.
`apps/guest-web/src/contrast.test.ts` computes every ratio and fails if a token drops below the
target. It also rejects raw colour values in `components.css`, so a hue cannot bypass the
tokens.

### Accent: signal orange

`--accent` is the bright signal. It is the only accent value to change when the brand hue moves:
the button fill and hover are `color-mix` darkenings of it, defined once in the same token block.

| Token | Light | Dark | Use |
| --- | --- | --- | --- |
| `--accent` | `#ea4c14` | `#ff6a2b` | Dots, glyphs, focus ring, progress ring |
| `--accent-fill` | `#b23a0f` | `#b34a1e` | Primary button fill |
| `--accent-hover` | `#9a320d` | `#99401a` | Fine-pointer hover |
| `--on-accent` | `#ffffff` | `#ffffff` | Label on the accent fill |
| `--selection` | 24% accent | 30% accent | Text selection |

White on the button fill is **5.99:1** in light and **5.36:1** in dark. The bright accent is
**3.79:1** on the light canvas, **3.45:1** on the card and **3.07:1** on a control; in dark it is
**6.88:1** on the canvas, **6.20:1** on the card and **5.00:1** on a control.

The accent may appear only on:

- the primary action in a view: the enabled send button, Add device in the app header, the
  primary pill in a dialog (Approve, Create invite, Save), and the guest Load/Download pill;
- the selected filter chip (an ink fill, so the hue stays for actions);
- small indicators: the focus ring, the pin glyph, the progress ring, and text selection.

Nothing else is coloured. Card action pills (Open, Save, Copy) are a neutral ink fill; all
other card actions are quiet grey text.

### Content-kind tiles

Every card leads with one tile. It is monochrome: a neutral fill with an ink glyph. The type is
carried by the letter or extension (T, R, PDF, PNG, RS, ZIP), never by colour.

| Token | Light | Dark | Contrast |
| --- | --- | --- | --- |
| Tile fill | `#ececef` | `#26262a` | — |
| Tile glyph | `#2b2b30` | `#f2f2f4` | 11.95 / 13.48 |

### Avatars

A device or author monogram is a neutral fill with ink initials, identical in both apps. There
is no per-identity hue; "You" on the guest page uses the same neutral chip.

### Semantic states

Semantic colour survives only as a tiny signal.

| Meaning | Token | Light | Dark | Use |
| --- | --- | --- | --- | --- |
| Synced | `--ok` | `#1a7f37` | `#4ade80` | Status dot only |
| Timer under five minutes | `--warn` | `#8a5300` | `#f5b544` | Plain guest timer text |
| Destructive / leaving | `--burn` | `#b3261e` | `#ff6b63` | Leave text, timer under one minute |
| Destructive fill | `--burn-fill` | `#b3261e` | `#c8352c` | Burn only inside the confirm dialog |

Light `--burn` on the card fill is **5.95:1** and dark is **6.36:1**. White on the filled Burn
button is **6.54:1** in light and **5.25:1** in dark. "Burn" in a card's action row is neutral
muted text; the only red in that flow appears once the confirm dialog opens.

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
