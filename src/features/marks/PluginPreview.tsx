import { useEffect, useState } from 'react';
import { Button, Modal, ModalBody, ModalContent, ModalFooter, ModalHeader } from '@/components/ui';
import { api } from '@/lib/ipc';
import { useAppStore } from '@/stores/app';
import type { PluginInfo, PluginResult, VideoInfo } from '@/types';
import { runPreview } from '../library/pluginPreview';
import { formatTime } from './format';

export function PluginPreview({ video }: { video: VideoInfo }) {
  const [open, setOpen] = useState(false);
  const [plugins, setPlugins] = useState<PluginInfo[]>([]);
  const [name, setName] = useState('');
  const [busy, setBusy] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  const [result, setResult] = useState<PluginResult | null>(null);
  useEffect(() => {
    if (!open) return;
    let active = true;
    setLoading(true); setResult(null); setError(''); setPlugins([]); setName('');
    api.getPlugins().then(list => {
      if (active) { setPlugins(list); setName(list.find(p => p.status === 'ready')?.name ?? ''); }
    }).catch(e => { if (active) setError(String(e)); }).finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [open]);
  useEffect(() => {
    if (!open) return;
    const escape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      event.preventDefault();
      event.stopImmediatePropagation();
      if (!busy) setOpen(false);
    };
    window.addEventListener('keydown', escape, true);
    return () => window.removeEventListener('keydown', escape, true);
  }, [busy, open]);
  const run = async () => {
    const plugin = plugins.find(p => p.name === name && p.status === 'ready');
    if (!plugin || busy) return;
    setBusy(true); setError(''); setResult(null);
    try { setResult(await runPreview(plugin, video, useAppStore.getState().settings.importDirectory)); }
    catch (e) { setError(String(e)); } finally { setBusy(false); }
  };
  return <><Button variant="secondary" onPress={() => setOpen(true)}>插件</Button>
    <Modal isOpen={open} onClose={() => { if (!busy) setOpen(false); }} hideCloseButton={busy} scrollBehavior="inside"><ModalContent>
      <ModalHeader>为当前视频运行插件</ModalHeader><ModalBody><strong>{video.name}</strong><p>使用已保存的插件参数。结果仅供预览，不会写入时间轴。</p>
      {loading ? <p role="status">正在读取插件…</p> : <label>选择插件<select className="block w-full rounded border bg-background p-2" value={name} disabled={busy} onChange={e => { setName(e.target.value); setResult(null); setError(''); }}><option value="" disabled>没有就绪插件或尚未选择</option>{plugins.map(p => <option key={p.name} disabled={p.status !== 'ready'} value={p.name}>{p.name}</option>)}</select></label>}
      {error && <p role="alert">{error}</p>}{result && <section aria-live="polite"><h3>预览结果 · {result.marks.length} 项</h3><ul>{result.marks.map((m,i) => <li key={i}>{formatTime(m.startTime)}{m.endTime != null && ' – '+formatTime(m.endTime)}　{m.label}</li>)}</ul>
        {result.logs.length > 0 && <details><summary>运行日志（{result.logs.length}）</summary><pre className="whitespace-pre-wrap break-words">{result.logs.join('\n')}</pre></details>}
        {result.evidencePaths.length > 0 && <details><summary>证据文件（{result.evidencePaths.length}）</summary><ul>{result.evidencePaths.map((path, i) => <li key={i} className="break-all">{path}</li>)}</ul></details>}
      </section>}
      </ModalBody><ModalFooter><Button variant="ghost" isDisabled={busy} onPress={() => setOpen(false)}>关闭</Button><Button isDisabled={!name || loading || busy} onPress={() => void run()}>{busy ? '运行中…' : '运行插件'}</Button></ModalFooter></ModalContent></Modal></>;
}
