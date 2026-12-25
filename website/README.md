# tako documentation site

Fumadocs + Next.js + MDX. Deployed to Vercel at
[tako.rust-dd.com](https://tako.rust-dd.com).

## Prerequisites

- [Bun](https://bun.sh) ≥ 1.3 (this project uses Bun, not pnpm/npm)
- Node 20+ (Bun bundles its own runtime, but `next` still talks to Node)

## Develop

```bash
cd website
bun install
bun run dev          # http://localhost:3000
```

## Production build

```bash
bun run build        # validates internal links, frontmatter schema, MDX
bun run start        # serve the production build locally
```

## Lint / audit

```bash
bun run typecheck    # tsc --noEmit
bun run lint         # ESLint: Next.js, React, hooks, and TypeScript rules
bun run lint:mdx     # frontmatter zod schema (scripts/lint-mdx.ts)
bun run audit        # full docs audit (see .claude/skills/docs-writing)
```

## Layout

```
website/
├── app/                   # Next App Router (RSC)
│   ├── (home)/            # landing page route group
│   ├── docs/              # /docs/* (Fumadocs pages)
│   ├── api/search/        # search route handler
│   ├── layout.tsx         # root provider + metadataBase
│   ├── layout.config.tsx  # nav links, repo URL
│   └── global.css         # Tailwind v4 + Fumadocs preset
├── content/docs/v2/       # 2.8.x docs, served at /docs/v2
├── content/docs/v3/       # unreleased 3.0 docs, served at /docs/v3
├── snapshots/v2/          # v2.8.1 copies of the examples the v2 pages show
├── components/            # custom MDX components (RustExample, VersionBanner)
├── lib/versions.ts        # docs versions and the stable one /docs redirects to
├── lib/source.ts          # Fumadocs source loader
├── proxy.ts               # unversioned /docs redirect, Markdown negotiation
├── scripts/               # docs-audit, lint-mdx
├── source.config.ts       # Fumadocs MDX config + tako frontmatter schema
├── next.config.mjs
└── tsconfig.json
```

## Versions

Each folder under `content/docs/` is a root folder, so the sidebar shows a
version switcher, and every page shows a banner naming its version.
`/docs` and unversioned `/docs/*` URLs redirect (307) to the stable version
in `lib/versions.ts`; a versioned path that only another version has
redirects there. When 3.0 ships, mark v3 released and make it
`stableVersion` there. A version whose examples no longer match the
workspace sets `snapshot` and reads them from `snapshots/<slug>/`.

## Adding a page

See `.claude/skills/docs-writing/SKILL.md` for the per-page recipe and the
page templates (transport / extractor / middleware / plugin / concept /
tutorial / guide).

## Deployment

Vercel project root directory: `website/`. Framework preset: Next.js.
Install command: `bun install --frozen-lockfile`. Build command: `bun run build`.
Production domain: `tako.rust-dd.com`.
