import { getCurrentWindow } from '@tauri-apps/api/window';
import { Minus, Square, X } from 'lucide-react';
import { isTauri } from '@/lib/ipc';
import { useAppStore } from '@/stores/app';

const names = { library: '素材库', marks: '时间轴', recognition: '识别', plugins: '插件管理', settings: '设置' };
export function TitleBar() {
  const page = useAppStore(s => s.page);
  const video = useAppStore(s => s.videos.find(v => v.id === s.selectedVideoId) ?? s.videos[0]);
  return <header data-tauri-drag-region className="flex h-11 shrink-0 select-none items-center gap-3 border-b border-divider bg-content1 pl-4 text-sm">
    <img className="pointer-events-none h-6 w-6" src="/logo.png" alt=""/><strong className="pointer-events-none">TimePin Studio</strong>
    <span className="pointer-events-none min-w-0 flex-1 truncate text-default-500">/　{names[page]}{page === 'marks' && video ? '　/　'+video.name : ''}</span>
    {isTauri() && <div className="flex">{([{label:'最小化',icon:Minus,action:()=>getCurrentWindow().minimize()},{label:'最大化／还原',icon:Square,action:()=>getCurrentWindow().toggleMaximize()},{label:'关闭窗口',icon:X,action:()=>getCurrentWindow().close()}]).map(({label,icon:Icon,action})=><button key={label} title={label} aria-label={label} className="grid h-11 w-12 place-items-center hover:bg-default-200 last:hover:bg-danger last:hover:text-white" onClick={()=>void action().catch(error=>useAppStore.setState({error:String(error)}))}><Icon size={16}/></button>)}</div>}
  </header>;
}
