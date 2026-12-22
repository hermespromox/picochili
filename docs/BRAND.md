# PicoChili Brand Guide

PicoChili is an ultra-lightweight, open-source AI agent framework built in Rust
for resource-constrained hardware. Its visual identity is a small red chili
pepper named **PicoChili** — a geometric pixel-art mascot on a 32×32 logical
pixel grid, legible from 16×16 favicons up to banners.

Tagline: **Small size. Serious heat.**

## Palette

| Name          | Hex       | Use                                                 |
|---------------|-----------|-----------------------------------------------------|
| Chili red     | `#E63946` | Primary brand accent (banner rule, UI accents)      |
| Charcoal      | `#18181B` | Wordmark on light backgrounds, banner background    |
| Green         | `#16A34A` | Primary accent green (links, success states)        |
| Mascot shades | `#EF4136`, `#D92F34`, `#B52532`, `#361B26` | Pepper body, outline and shadows |
| Mascot greens | `#83D66B`, `#319A57`, `#176341` | Stem highlight, mid and shadow      |
| Mascot extras | `#FFA58A`, `#FF8261` | Pepper highlights (pixel art only)      |
| White         | `#FFFFFF` | Wordmark and tagline on dark backgrounds            |

Do not introduce other colours. Gradients, shadows and photographic effects are
not part of the identity.

## Files

| File | Purpose |
|------|---------|
| `assets/brand/emblem.svg` | Canonical mascot emblem (pixel `picochili-logo`, 32×32 grid, transparent) |
| `assets/brand/favicon.svg` | 16×16 favicon derived from the emblem (32 grid, `crispEdges`) |
| `assets/brand/logo.svg` | Light-background lockup: emblem + "PicoChili" wordmark (272×72) |
| `assets/brand/logo-dark.svg` | Dark-background lockup (white wordmark) |
| `assets/brand/banner.svg` | README banner (1200×300): charcoal background, mascot, wordmark, tagline |
| `assets/brand/mascot/` | Official pixel mascot pack: 28 SVG states (`picochili-logo.svg`, `picochili-idle.svg`, `picochili-thinking.svg`, `picochili-working.svg`, `picochili-coding.svg`, `picochili-approval.svg`, `picochili-error.svg`, `picochili-success.svg`, …), `preview.png`, `README.md` |

`assets/brand/mascot/picochili-logo.svg` is the source of truth for the emblem;
the other files in `assets/brand/` are derived from it. Named state assets
(`picochili-idle`, `-thinking`, `-working`, `-coding`, `-searching`, `-reading`,
`-talking`, `-listening`, `-approval`, `-memory`, `-multi-agent`, `-success`,
`-error`, `-warning`, `-security`, `-offline`, `-sleeping`, `-starting`,
`-connecting`, `-downloading`, `-updating`, `-paused`, `-fast`, `-celebrating`,
`-love`, `-debugging`, `-ready`) are intended to reflect actual agent state in
UI surfaces; keep textual status labels available for accessibility.

The web chat UI embeds the emblem inline and provides the favicon as a
self-contained URL-encoded `data:image/svg+xml` link (no external requests).
`crates/pico-ext/src/webui.rs` (`FAVICON_DATA_URI` and the inline header SVG)
holds the embedded copy; re-encode it when the emblem changes.

## Usage

- **Logo lockup:** use `logo.svg` on light surfaces and `logo-dark.svg` on dark
  surfaces. Keep clear space around the lockup of at least the height of the
  pepper's stem; do not stretch, rotate, recolour, add effects, or crop the
  emblem.
- **Emblem only:** use `emblem.svg` / `mascot/picochili-logo.svg` where the name
  already appears, such as app icons, avatars, and compact headers.
- **Banner:** `banner.svg` is intended for the top of the README and similarly
  wide header slots. Keep its 4:1 aspect ratio.
- **Mascot states:** use `mascot/picochili-<state>.svg` at any integer multiple
  of 32 px. Do not mix state badges (the small icons next to the pepper) into
  the logo.
- **Minimum size:** the full lockup should not be shown below 128 px wide; below
  that, use the emblem alone.

## The 16×16 rule

The favicon must remain recognisable at 16×16 CSS pixels. `favicon.svg` keeps
the 32×32 pixel grid with `shape-rendering="crispEdges"` at `width="16"
height="16"`, so each logical pixel maps to a half CSS pixel without blurring
the silhouette; do not add detail, fine lines, small text, or extra colours at
this size. Any future emblem change must be checked by rendering at 16×16 before
merging.

## Licence

All PicoChili brand assets in `assets/brand/` (including the mascot pack in
`assets/brand/mascot/`) are released under the same MIT licence as the rest of
the repository (see `LICENSE`).
