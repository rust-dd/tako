import { llmsIndex } from '@/lib/llm';
import { defaultVersion } from '@/lib/versions';

export const revalidate = false;

export function GET() {
  return new Response(llmsIndex(defaultVersion), {
    headers: { 'Content-Type': 'text/plain; charset=utf-8' },
  });
}
