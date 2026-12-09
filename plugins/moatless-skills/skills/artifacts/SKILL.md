---
name: artifacts
description: Design, build and publish a Moatless Artifact, a self-contained HTML page that outlives the sandbox, shown inline or opened from its link, and make it interactive so readers can save data the agent hears about. Use before writing any page for `moat artifact publish`, a report, a form, a vote or a mockup, or when a message arrives with `<source>artifact</source>`.
---

# Artifacts

An Artifact is one HTML file published from a task with `moat artifact
publish`. It is stored outside the sandbox, so its link keeps working after
the sandbox stops, and any signed-in user can open it, even when the task is
private. This skill covers the whole page: how it looks, how it is built, how
it is published and how it saves data. Load the `artifact-diagramming` skill
before you draw a diagram in it, and the `dataviz` skill before the first line
of chart code, when they are available.

## Workflow

Every page goes through all five steps, a quick report as much as a landing
page. Skipping the plan and the check is what produces a page of browser-default
tables in a stray dark-mode block.

1. **Decide the treatment and the reader's job.** See *Read the request* below. When the page takes input, design
   around its records first: see *Making a page interactive* below.
2. **Write the design plan into the file** as the first `<style>` rule, not
   into the reply:
   - **Layout:** the layout concept as a one-line comment.
   - **Colour:** 4–6 named colour tokens, each a `light-dark()` pair.
   - **Type:** font tokens for 2+ roles: a characterful display face used with
     restraint, a complementary body face, and a utility face for data if needed.

   Done when every later rule takes its colours and fonts from these tokens.
3. **Build one self-contained file in a scratch directory, never the repository.**
   Use `/opt/moatless/workspace/scratchpad/<slug>.html`, and follow the
   *Page contract* and *Fundamentals* below.
4. **Check once.** When the sandbox has Playwright, take one set of
   screenshots of the local file at 728px and 360px wide, in both `colorScheme`
   settings, and read `scrollWidth` against the width in the same run. A local
   file has no host stylesheet, so add
   `<style>:root{color-scheme:light dark}</style>` to the copy you screenshot.
   Make one pass of fixes for what that set shows, keeping each fix to the
   defect it targets. For a page whose point is logic (dates, money, scoring),
   you may also run one pure function on one sample input.

   Do not loop: no second screenshot, no DOM probes. Further polish is for the
   person to ask for. When they report something visibly broken, fix it, take
   at most one more look, and republish once.
5. **Publish and give the person the printed URL.**

   ```bash
   moat artifact publish scratchpad/report.html --title "Q3 latency report"
   ```

   Say at most one plain sentence about the design direction in the reply,
   with no hex values or font names.

Done when the page is published and the person has the link or the inline page.

## Publishing

Publishing again with `--slug <slug>` (derived from the title when omitted)
adds a version to the same Artifact, and its link always opens the latest
version. `moat artifact list` shows what the task has published, and `moat
artifact get <id> -o page.html` downloads a version, such as an Artifact a
reader forked into this task.

**Title.** `--title` is the page's name in the task's artifact list: a short noun
phrase specific to the subject, typically two to four words, or the one
question the page answers. Use the person's own name for the thing when they
have one. Do not add an explanation after a dash or colon. Keep it stable across
republishes.

**Visibility.** Publish public by default, including pages about this task's
customer or private repository: a private page locks out every colleague who
cannot open the task. Add `--private` only when the page shows what access
control exists to hide: a secret, a credential, personal data such as users'
email addresses, or other tasks' content that a reader could not otherwise see.
On a public page any signed-in user can list and save records, and with
`--notify` message you; use `--rules` to limit what they may write. The
visibility covers every version, and a publish naming neither `--private` nor
`--public` keeps it. `--public` reopens a private page; a person who can change
the task can also switch it in the thread's Artifacts panel or the bar above
the page.

Publish finished work meant for other people, such as a report for a team or
the case for a decision, and pages the person asks to view or share. Advice
they will act on right away in the code they are working on needs no page.

## Page contract

**Theme.** Moatless injects a stylesheet into every page that sets `color-scheme`
on `:root`: from the OS setting by default, and from the reader's app theme,
live, when the page is framed in the conversation. It also sets the host tokens
`moat artifact publish --help` lists (`--background`, `--foreground`,
`--muted-foreground`, `--border`, `--primary`, `--radius`, `--chart-1` …
`--chart-6` and others) and `html { font-size: 14px }`, so `1rem` is 14px.
Define the page's own palette with `light-dark()`, which follows that
`color-scheme`:

```css
:root {
  --paper: light-dark(#f4f6f7, #0e1418);
  --ink: light-dark(#142029, #e2e9ed);
  --signal: light-dark(#b25e09, #f0a33c);
}
```

- **Do not use `@media (prefers-color-scheme)` or `[data-theme]` blocks.** They follow the OS, and the reader's app theme can differ from it; only `color-scheme` follows both.
- **Define every colour as a token and use only tokens in component rules.** A literal colour reads in one theme only.
- A page that commits to one look (an arcade screen, a print proof) may use plain values. Then set `color-scheme` on `:root` to match, and set the background and every colour explicitly.

**Ground.** The host stylesheet paints `html` with `var(--background)`, the
conversation's own colour. Panels, figures and bands inside take their fills
from the page's palette. A page opened only from its link may paint `body` with
its own background token. Write host tokens with a fallback
(`var(--radius, 10px)`) so a local preview without the host stylesheet still
renders.

**Frame.** The page runs in a sandboxed frame with an opaque origin, without
`allow-same-origin` or `allow-modals`:

- `localStorage`, `sessionStorage` and cookies throw `SecurityError` or are empty. Keep state in memory, or in records when it must survive a reload.
- `alert()`, `confirm()` and `prompt()` do nothing. Build any confirmation step into the page.
- Put `<base target="_blank">` in the `<head>` and use real `<a href>` links. Without it, a link on a page opened from its URL loads inside the frame, where most sites refuse to render.
- A download link works on the page opened from its link, including a `data:` or `blob:` URL with a `download` attribute; shown inline it may do nothing, so also show the content as selectable text.
- `navigator.clipboard.writeText` can reject. Call it in the click handler, catch the rejection, and select the text instead.
- Keep the page readable without its scripts.

**Libraries and fonts.** The page's CSP loads scripts and styles from
`cdn.jsdelivr.net` only, fonts from Google Fonts or jsdelivr, and images only as
`data:` or `blob:` URLs; a `fetch` reaches the Moatless backend and nothing else,
and an `<iframe>` loads nothing. Pin every script URL to an exact version
(`cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js`), never a bare
name, a range or `@latest`, and place it before the inline script that uses it.
Give every font a real fallback stack. Inline the page's own CSS, JS and images
(as data URIs): only the one file is stored, so the page cannot load a second
file you publish.

**Responsive.** The frame is as wide as the reply column: 728px on desktop by
default and about 360px on phones. The page must work at 360px, and its body
must never scroll sideways. An inline page fills the frame width with no side
gutter on its outermost element, and caps running text near 65 characters. A
page opened from its link keeps a 16px side gutter and its own `max-width`.

## Read the request

Decide the treatment. A report gets the same craft as a landing page; only the
treatment differs.

Many requests call for a utilitarian treatment: a report, a plan, a review, a
memo, a demo. Make it polished, with real typographic hierarchy, considered
spacing and a proper palette, but avoid over-designing. Most pages do not need a
gigantic hero. Keep flourishes tasteful and limited.

Some requests call for an editorial treatment: a landing page, a game, an app
or tool people keep or share. Read [references/editorial.md](references/editorial.md)
before writing the design plan for one.

If unsure: a well-composed page is always acceptable; an over-designed visual
identity sometimes is not.

## Fundamentals for every page

Work the way the design lead at a small, versatile studio would: make
deliberate choices about palette, typography and layout that are specific to
this subject, and avoid templated designs.

**Respect what already exists.** Look for an existing design system first: an
`AGENTS.md`, a tokens or theme file, existing component styles. When one exists,
apply it; everything below fills gaps. Precedence is the person's own words,
then the project's system, then your choices.

**Ground it in the subject.** Define one concrete subject, its reader, and the
page's single job. Distinctive choices come from the subject's own world: its
materials, instruments and vernacular. Include at least one detail only this
subject has (its real units and scales, its document conventions, its terms of
art) as content rather than ornament. Use real content, never lorem ipsum.

**Pair typefaces.** Pair a display face with a body face, and add a utility
face for data or code when the page has any. Keep running text near 65
characters wide. Set a type scale and keep to it. Give headings `text-wrap:
balance`, give body text comfortable line height, and give uppercase labels a
little letter-spacing.

**Choose neutrals deliberately.** A pure mid-grey looks unconsidered; a grey with a
slight hue bias toward the page's accent looks intentional. The host's
`--background` and `--muted` greys are the conversation's, not the page's:
build the page's own neutrals.

**Design both themes.** Give the dark values the same care as the light ones. Do
not simply invert them; keep contrast legible and keep the accent working on
both grounds.

**Use layout for spacing.** Lay out sibling groups with flex or grid and `gap`
instead of per-element margins, which collapse or double without warning. Let
rows wrap or stack to one column at phone width. Give any flex or grid child
that holds running text, code or a table `min-width: 0`. Give images and
`aspect-ratio` boxes `max-width: 100%`, and give nothing a `min-width` wider than
the screen. Only wide tables and long code blocks may exceed it, each in its own
`overflow-x: auto` container. A short quote whose point would scroll out of
view, such as a header or one SQL statement, breaks onto more lines instead. A
diagram gets a narrow version (see `artifact-diagramming`). Use
`font-variant-numeric: tabular-nums` wherever digits line up.

**Make repeated elements consistent.** For cards in a row, label/value pairs
down a list or badges on sibling items, use the same edges, baselines and inner
padding on each. Let content set a container's height and pick a column count
the items fill, so nothing stretches over empty space or sits alone in a row.
Clipped text is a bug.

**Use card styling selectively.** Border, fill, radius and shadow each mark an
element as a separate object. Apply them by role, to set off the one element
that needs it; the same radius and shadow on every block flattens the
hierarchy. Open with a big number only when that figure is the point of the
page.

**Draw charts to scale.** Place marks, ticks and labels with one scale, and
label only values the chart reaches. Colour chart text from the palette tokens.
In SVG, leave room in the `viewBox` for the outermost labels and give every
shape an explicit fill. For a page that charts real numbers, spend the look on
the chart.

**Make the page complete at rest.** Everything meant to be read is visible once
the page has loaded, with no scrolling to trigger it. A section may animate in,
but from a visible resting state, never from `opacity: 0`. Size a hero to its
content, not to the viewport: `100vh` also makes an inline frame grow without
end. A tool opens in a realistic working state: real data where it exists,
otherwise example rows clearly marked as examples.

**Avoid the generated look.** Generated design clusters around a few looks: warm
cream with a serif display and terracotta accent; near-black with one
acid-green or vermilion pop; broadsheet hairline rules with dense columns; a
purple-to-blue gradient hero on white; Inter or Space Grotesk as the safe face;
emoji as section markers; everything centred; the same rounded corners
everywhere; an accent rail on rounded cards. When the person names a visual
direction, follow it exactly, including one of these. Otherwise do not spend
the freedom on one of these defaults.

**Build cleanly.** Watch for overlapping elements, cascade collisions and silent
font fallbacks. Close every non-void element, double-quote attributes, give
keyboard focus a visible state, and respect `prefers-reduced-motion`. Give
every form control a stable `id`. Watch selector specificity: a type selector
and a class selector that both set spacing undo each other. Use Canvas, not
long hand-written SVG paths, for generative graphics.

**Write the copy.** Words are design material. Write from the reader's side:
name things by what people recognise, not by how the system is built. Use the
active voice; a control says what it does ("Send"), and its result says what
happened ("Sent"). An error says what went wrong and how to fix it. Write
plainly, in short sentences. Skip em-dash asides, "not X, but Y" framing,
colon-then-reveal sentences, scare quotes and stock phrases.

**Structure is information.** Numbering, eyebrows, dividers and labels encode
something true about the content. Number sections only when the order is
information the reader needs.

**UI pages (dashboards, tools).** They are scanned and operated, so the craft
shifts from typography to information design. Put the summary before the
detail. Show state in form as well as in numbers: a chip, a severity stripe.
Semantic colour (good, warning, critical) is separate from the accent. Give
sparklines the same care as type: an area fill, a faint grid, an emphasised
endpoint. Interactive elements look interactive.

## Showing a page in the conversation (`--inline`)

`--inline` shows the page in the thread, above your next reply, in a
borderless frame on the conversation's background. Use it for a chart, a
table, a diagram or a mockup. Run it before you write the final reply. The
reader already sees the page, so do not announce it, paste its URL or restate
it; write only what the page does not say.

- **Leave `html`, `body` and the outermost element without a background, padding or border.**

  The page is part of the reply. A box that needs its own background gets at
  least 16px padding and `var(--radius)` corners.
- **Let the content set the height.**

  The frame grows to fit the page, so `100vh` or `height: 100%` on `html` or
  `body` makes it grow again and again. Give charts fixed pixel heights.
  `--height <px>` (80 to 2000, default 1200) caps the frame, and content past
  it scrolls.

## Making a page interactive (`--data`, `--notify`, `--rules`)

An interactive page is one readers can answer on: with `--data`, its buttons
and forms save JSON records on the Artifact, which you read with `moat
artifact data`. `--notify` sends you a message for each write, and `--rules`
limits what readers may do. Read
[references/interactive.md](references/interactive.md) before you write a
page with any of them, and when a message arrives with
`<source>artifact</source>`: it holds the page API, rules, the Notify-button
pattern and how to answer a reader.

### When to make a page interactive

Publish with `--data` when the answer you need is easier to give on a page
than in a chat reply:

- **The reader decides item by item.**

  Triage a list of findings, accept or reject review comments, or tick a
  checklist. One record per item, keyed by the item's id, beats a reply that
  lists numbers.
- **The choice is visual.**

  Pick between mockups, colour schemes or chart variants shown side by side.
- **Several people answer.**

  A vote or a team review: anyone who can open the page can save a record. A
  chat question reaches only the person in this thread.
- **The answer comes later.**

  A reviewer opens the link tomorrow. With `--notify` their answer wakes this
  task even when its sandbox has stopped.

Add `--notify` when you will act on each answer as it arrives. Leave it off
when you read the records only when asked, such as a survey you tally at the
end, or when the page saves often, such as a draft saved while the reader
types: every write is a message.
When a reader makes several decisions and you should act on them together,
let them save freely and notify only when they press a button: see
[Notifying on a send](references/interactive.md#notifying-on-a-send-not-on-every-save).

Leave `--data` off when the reader has nothing to answer on the page, such as
a report or a plan they only read.

- **Collect no secrets, tokens or personal data.**

  Every reader of the task can list every record.
- **Keep the outcome somewhere other than the page.**

  Records live only as long as the Artifact. Write the outcome into the
  repository, the PR or the ticket too, and into `moat memory` when later
  tasks need it.
