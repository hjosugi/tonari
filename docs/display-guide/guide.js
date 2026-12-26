'use strict';
const $ = selector => document.querySelector(selector);
const all = selector => [...document.querySelectorAll(selector)];
const descriptions = [
  '隣のPCをもう一枚のディスプレイに。左で文章を書きながら、右に資料を広げられます。',
  '2台に同じ画面を映します。手元の操作を相手に見せたり、離れたPCの画面を確認したりできます。',
  'それぞれのPCで別のアプリを動かしながら、1組のキーボードとマウスで操作先を切り替えます。'
];
const alternatives = ['2台にまたがって一つの風景が広がる拡張表示','同じ山の風景を2台に映したミラー表示','風景と文書を別々に表示し、ポインターが隣のPCに移る入力共有'];
function selectMode(mode) {
  $('.art').dataset.mode = mode;
  $('.art').setAttribute('aria-label',alternatives[mode]);
  $('#description').textContent = descriptions[mode];
  all('button[data-mode]').forEach(b=>b.setAttribute('aria-pressed', b.dataset.mode === mode));
}
all('button[data-mode]').forEach(b=>b.onclick = ()=>selectMode(b.dataset.mode));

// Keep the audio local. The chapter list can be used with or without playback.
const audio = $('#audio'), seek = $('#seek'), script = $('#script'), play = $('#listen-btn');
function clock(t) {
  return Math.floor(t/60) + ':' + String(Math.floor(t%60)).padStart(2,'0');
}
const levels = narration.bars.map((x,i)=>{
  const h = Math.min(44,Math.max(5,(x-21)*4));
  return '<rect x="'+(4*i+1)+'" width="2.4" y="'+(23-h/2)+'" height="'+h+'" rx="1.2"/>';
}).join('');
$('#levels').innerHTML = '<defs><clipPath id="progress"><rect id="amount" height="46" width="0"/></clipPath></defs><g fill="#558580">'+levels+'</g><g fill="#045f56" clip-path="url(#progress)">'+levels+'</g>';
function updateTime() {
  const end = audio.duration || narration.duration;
  const time = audio.currentTime;
  seek.max = end;
  seek.value = time;
  seek.setAttribute('aria-valuetext',clock(time)+' / '+clock(end));
  $('#clock').textContent = clock(time)+' / '+clock(end);
  $('#amount').setAttribute('width',String(328*time/end));
}
function playing() {
  const stopped = audio.paused || audio.ended;
  play.setAttribute('aria-label',stopped?'音声解説を再生':'音声解説を一時停止');
  play.querySelector('use').setAttribute('href',stopped?'#play':'#pause');
}
async function startAudio() {
  $('#audio-error').hidden = true;
  try { await audio.play(); } catch { $('#audio-error').hidden = false; }
}
play.onclick = ()=>audio.paused ? startAudio() : audio.pause();
['play','pause','ended'].forEach(e=>audio.addEventListener(e,playing));
['loadedmetadata','timeupdate','ended'].forEach(e=>audio.addEventListener(e,updateTime));
seek.oninput = ()=>{audio.currentTime=Number(seek.value);updateTime();};
updateTime();
$('#show-script').onclick = ()=>script.showModal();
for(const {title,start,text} of narration.chapters){
  const b = document.createElement('button'), p = document.createElement('p');
  b.textContent = '▶  '+clock(start)+'　'+title;
  b.className = 'text-btn';
  b.onclick = ()=>{script.close(); audio.currentTime=start; startAudio();play.focus();};
  p.textContent = text;
  $('#chapters').append(b,p);
}

// Search never changes the product data or the visitor's other filters.
const host = $('#host'), client = $('#client'), query = $('#query'), more = $('#more');
for(const [select,key] of [[host,'hosts'],[client,'clients']]){
  for (const item of new Set(products.flatMap(p=>p[key]))) select.add(new Option(item,item));
  select.onchange = refresh;
}
let kind = 'all', expanded = false;
const norm = value => value.normalize('NFKC').toLowerCase().trim();
const maxRows = 6;
function render() {
  const words = norm(query.value).split(/\s+/);
  const matches = products.filter(p => {
    const search = norm([p.name, p.focus, p.detail,...p.hosts,...p.clients,...p.modes.map(n=>labels[n])].join(' '));
    return (kind==='all'||p.modes.includes(Number(kind))) &&
      (!host.value||p.hosts.includes(host.value)) &&
      (!client.value||p.clients.includes(client.value)) &&
      words.every(w=>search.includes(w));
  });
  const n = matches.length;
  $('#count').textContent = n+'件';
  $('#reset').hidden = kind==='all' && !query.value && !host.value && !client.value;
  $('#empty').hidden = n!==0;
  $('#list').hidden = !n;
  const rows = $('#rows');
  rows.replaceChildren();
  const names = (name,items)=>'<span class="os"><small>'+name+'</small>'+items.join('・')+'</span>';
  for(const p of matches.slice(0,expanded?n:maxRows)){
    const d = document.createElement('details');
    // Only the static records in data.js are inserted into this markup.
    d.innerHTML = '<summary class="columns"><b>'+p.name+'</b>'+names('送信側',p.hosts)+names('受信側',p.clients)+
      '<span class="focus">'+p.focus+'</span><svg class="icon" aria-hidden="true"><use href="#down"/></svg></summary>'+
      '<div class="product-detail"><strong>'+p.modes.map(m=>labels[m]).join('・')+'</strong><p>'+p.detail+'</p>'+
      '<a href="'+p.url+'" target="_blank" rel="noopener noreferrer">'+p.name+' の公式資料 <svg class="icon" aria-hidden="true"><use href="#go"/></svg></a></div>';
    rows.append(d);
  }
  more.hidden = n<=maxRows;
  more.textContent = expanded?'先頭の'+maxRows+'件に戻す':'残りの'+(n-maxRows)+'件を表示';
  more.setAttribute('aria-expanded',expanded);
}
function refresh() {expanded=false;render();}
function filter(mode) {
  kind = mode;
  all('button[data-kind]').forEach(b=>b.setAttribute('aria-pressed',mode===b.dataset.kind));
  refresh();
}
all('button[data-kind]').forEach(b=>b.onclick = ()=>filter(b.dataset.kind));
query.oninput = refresh;
$('#reset').onclick = $('#clear').onclick = ()=>{
  query.value = host.value = client.value = '';
  filter('all');
  query.focus({preventScroll:true});
};
more.onclick = ()=>{
  expanded = !expanded;
  render();
  if(expanded) $('#rows').children[maxRows].querySelector('summary').focus();
  else { $('#catalog').scrollIntoView(); all('button[data-kind]').find(b=>b.getAttribute('aria-pressed')==='true').focus({preventScroll:true}); }
};
render();

const latency = $('#latency'), fps = $('#fps');
function simulate(){
  const ms = Number(latency.value)/10;
  const frames = ms * parseInt(fps.value,10)/1000;
  const caption = ms.toLocaleString('ja-JP', {minimumFractionDigits:1,maximumFractionDigits:1})+' ms';
  $('#ms').textContent = caption;
  latency.setAttribute('aria-valuetext',caption);
  const late = ms >= 16;
  $('#deadline').style.width = Math.min(100,ms/16*100)+'%';
  $('#deadline').classList.toggle('late',late);
  $('#result').textContent = '1往復は約 '+frames.toFixed(2)+' フレーム分です。'+
    (late?'往復だけで待ち時間の上限に達するため、再送は間に合わない見込みです。':'往復だけなら上限まで '+(16-ms).toFixed(1)+' ms の余裕があります。');
  all('[data-rtt]').forEach(b=>b.setAttribute('aria-pressed',b.dataset.rtt===latency.value));
}
function setRange(wide, value) {
  latency.max = wide ? 20000 : 400;
  latency.value = value;
  $('#limit').textContent = wide ? '2,000 ms' : '40 ms';
  $('#zoom').textContent = wide ? '0〜40 ms を拡大' : '全範囲を表示';
  simulate();
}
$('#zoom').onclick = ()=>setRange(latency.max==='400',latency.value);
all('[data-rtt]').forEach(b=>b.onclick=()=>setRange(Number(b.dataset.rtt)>400,b.dataset.rtt));
latency.oninput = fps.onchange = simulate;
simulate();

for(const [version,date,title,detail] of releases){
  const item = document.createElement('details');
  item.innerHTML = '<summary><span>2026年'+date+'</span><b>v'+version+'</b><strong>'+title+
    '</strong><svg class="icon" aria-hidden="true"><use href="#down"/></svg></summary>'+
    '<div><p>'+detail+'</p><a href="'+source+'/releases/tag/v'+version+'" target="_blank" rel="noopener noreferrer">リリースノートを開く <svg class="icon" aria-hidden="true"><use href="#go"/></svg></a></div>';
  item.open = version===releases.at(-1)[0];
  $('#timeline').append(item);
}
