import { llmsIndex } from '@/lib/llm';
import { stableVersion } from '@/lib/versions';

export const revalidate = false;

export function GET() {
  return new Response(llmsIndex(stableVersion), {
    headers: { 'Content-Type': 'text/plain; charset=utf-8' },
  });
}
