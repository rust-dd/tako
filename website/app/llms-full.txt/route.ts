import { llmsFull } from '@/lib/llm';
import { defaultVersion } from '@/lib/versions';

export const revalidate = false;

export async function GET() {
  return new Response(await llmsFull(defaultVersion), {
    headers: { 'Content-Type': 'text/plain; charset=utf-8' },
  });
}
