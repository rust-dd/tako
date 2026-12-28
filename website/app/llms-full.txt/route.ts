import { llmsFull } from '@/lib/llm';
import { stableVersion } from '@/lib/versions';

export const revalidate = false;

export async function GET() {
  return new Response(await llmsFull(stableVersion), {
    headers: { 'Content-Type': 'text/plain; charset=utf-8' },
  });
}
