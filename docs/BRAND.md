# PicoChili Brand Guide

PicoChili is an ultra-lightweight, open-source AI agent framework built in Rust
for resource-constrained hardware. Its visual identity is a small red chili
pepper: minimal, flat, geometric, and legible even at favicon scale.

Tagline: **Small size. Serious heat.**

## Palette

| Name       | Hex       | Use                                              |
|------------|-----------|--------------------------------------------------|
| Chili red  | `#E63946` | Pepper body, primary accent                      |
| Charcoal   | `#18181B` | Wordmark on light backgrounds, outline, banner bg |
| Green      | `#16A34A` | Pepper stem                                      |
| White      | `#FFFFFF` | Wordmark and tagline on dark backgrounds         |
| Transparent | —        | Logo and emblem backgrounds                      |

Do not introduce other colours. Gradients, shadows and photographic effects are
not part of the identity.

## Files

| File | Purpose |
|------|---------|
| `assets/brand/emblem.svg` | Emblem only (64×64), transparent background |
| `assets/brand/favicon.svg` | 16×16 optimised favicon emblem |
| `assets/brand/logo.svg` | Light-background lockup: emblem + "PicoChili" wordmark (256×64) |
| `assets/brand/logo-dark.svg` | Dark-background lockup with white wordmark and outline (256×64) |
| `assets/brand/banner.svg` | README banner (1200×300): charcoal background, emblem, wordmark, tagline |

The web chat UI embeds the emblem inline and provides the favicon as a
self-contained URL-encoded `data:image/svg+xml` link (no external requests).
`crates/pico-ext/src/webui.rs` (`FAVICON_DATA_URI`) is the single source for the
embedded favicon copy.

## Usage

- **Logo lockup:** use `logo.svg` on light surfaces and `logo-dark.svg` on dark
  surfaces. Keep clear space around the lockup of at least the height of the
  pepper's stem; do not stretch, rotate, recolour, add effects, or crop the
  emblem.
- **Emblem only:** use `emblem.svg` where the name already appears, such as app
  icons, avatars, and compact headers.
- **Banner:** `banner.svg` is intended for the top of the README and similarly
  wide header slots. Keep its 4:1 aspect ratio.
- **Minimum size:** the full lockup should not be shown below 128 px wide; below
  that, use the emblem alone.
- **Backgrounds:** the emblem has a charcoal outline and reads on both light and
  dark surfaces; on dark surfaces the outline acts as a white keyline in the
  dark lockup and banner.

## The 16×16 rule

The favicon must remain recognisable at 16×16 CSS pixels. `favicon.svg` uses a
`viewBox="0 0 16 16"` with a bold silhouette: a single saturated red pepper body
with a thick green stem, and no stroke thinner than 1.5 px. Do not add detail,
fine lines, small text, or multi-colour effects at this size. Any future favicon
change must be checked by rendering at 16×16 before merging.

## Licence

All PicoChili brand assets in `assets/brand/` are original works released under
the same MIT licence as the rest of the repository (see `LICENSE`).
