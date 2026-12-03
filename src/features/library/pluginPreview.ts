import { api } from '@/lib/ipc';
import type { PluginInfo, VideoInfo } from '@/types';

const key = (name: string) => 'timepin.plugin.params.' + name;
export function saveParameters(name: string, params: Record<string, unknown>) {
  localStorage.setItem(key(name), JSON.stringify(params));
}
export function readParameters(plugin: PluginInfo): Record<string, unknown> {
  let saved: Record<string, unknown> = {};
  try { saved = JSON.parse(localStorage.getItem(key(plugin.name)) ?? '{}') ?? {}; } catch { /* Fall back to manifest defaults. */ }
  return Object.fromEntries(Object.entries(plugin.parametersSchema ?? {}).map(([k,s])=>[k,saved[k] ?? s.default ?? '']));
}
export function runPreview(plugin: PluginInfo, video: VideoInfo, directory: string | null, params = readParameters(plugin), task = 'task-'+Date.now()) {
  return api.runPlugin(plugin.name, video, params, (directory || 'plugin-output')+'/plugin-output/'+plugin.name+'/'+task);
}
