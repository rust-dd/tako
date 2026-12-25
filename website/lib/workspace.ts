import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { DocsVersion } from '@/lib/versions';

export const workspaceRoot = join(process.cwd(), '..');

export function readWorkspaceFile(path: string) {
  return readFileSync(join(workspaceRoot, path), 'utf8');
}

/** Where a docs version's `RustExample` paths resolve: its snapshot, or the live workspace. */
export function exampleRoot(version?: DocsVersion) {
  return version?.snapshot ? join(process.cwd(), 'snapshots', version.slug) : workspaceRoot;
}

export const crateVersion =
  /^\[workspace\.package\][^[]*?^version = "([^"]+)"/m.exec(readWorkspaceFile('Cargo.toml'))?.[1] ??
  '2.0.0';

export const crateMinorVersion = crateVersion.split('.').slice(0, 2).join('.');
