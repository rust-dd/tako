import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { DocsVersion } from '@/lib/versions';

const workspaceRoot = join(process.cwd(), '..');

/** Where a docs version's `RustExample` paths resolve: its snapshot, or the live workspace. */
export function exampleRoot(version?: DocsVersion) {
  return version?.snapshot ? join(process.cwd(), 'snapshots', version.slug) : workspaceRoot;
}

function readCrateVersion() {
  const manifest = readFileSync(join(workspaceRoot, 'Cargo.toml'), 'utf8');
  const version = /^\[workspace\.package\][^[]*?^version = "([^"]+)"/m.exec(manifest)?.[1];
  if (!version) throw new Error('The workspace Cargo.toml has no package version');
  return version;
}

export const crateVersion = readCrateVersion();

/** Cargo picks a release candidate only for a requirement that names one. */
const candidate = crateVersion.includes('-');

/** What a `Cargo.toml` asks for: `3.0`, or a release candidate in full. */
export const crateRequirement = candidate ? crateVersion : crateVersion.split('.').slice(0, 2).join('.');

export const cargoAdd = candidate ? `cargo add tako-rs@${crateVersion}` : 'cargo add tako-rs';
