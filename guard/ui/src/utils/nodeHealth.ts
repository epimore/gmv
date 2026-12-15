import type { NodeInfo } from '@/api/client';

export type NodeHealthLevel = 'offline' | 'warning' | 'ready';

const kindLabels: Record<string, string> = {
  session: 'Session',
  stream: 'Stream',
  avai: 'AVAI',
  'gmv-center-agent': 'Agent',
};

export function nodeKindLabel(kind: string): string {
  return kindLabels[kind] ?? kind;
}

export function nodeHealthLevel(node: NodeInfo): NodeHealthLevel {
  if (node.health === 'OFFLINE' || node.connection !== 'CONNECTED') return 'offline';
  if (node.health !== 'READY' || node.scheduling !== 'ENABLED') return 'warning';
  return 'ready';
}
