import { invoke, translateBlocks as translateBatch } from './backend';
import { readingOrder, wrapText, type DocumentBlock } from './document-layout';
import type { LocalPdf } from './document-pdf';

interface PageText { blocks: DocumentBlock[]; outputs: string[] }

export function initDocument(available: () => boolean): { close: () => Promise<void>; readonly active: boolean } {
  const element = <T extends HTMLElement>(id: string): T => document.getElementById(id) as T;
  const dialog = element<HTMLDialogElement>('document-dialog');
  const input = element<HTMLInputElement>('document-file');
  const canvas = element<HTMLCanvasElement>('document-canvas');
  const stage = element('document-stage');
  const view = element('document-view');
  const overlay = element('document-overlay');
  const target = element<HTMLSelectElement>('document-target');
  const pageInput = element<HTMLInputElement>('document-page');
  const original = element<HTMLButtonElement>('document-original');
  const translate = element<HTMLButtonElement>('document-translate');
  const save = element<HTMLButtonElement>('document-save');
  const message = element('document-status');
  const detail = element('document-detail');
  let pdf: LocalPdf | null = null;
  let file: File | null = null;
  // Keep only normalized text regions and results between pages.
  const pages = new Map<number, PageText>();
  const rotations = new Map<number, number>();
  const ocrPages = new Set<number>();
  let complete = false, saving = false, navigating = false;
  let page = 1, count = 1, zoom = 1, generation = 0;
  let work: Promise<void> | null = null;
  let cancellation: Promise<void> | null = null;
  let nativePending = false;
  let blocks: DocumentBlock[] = [], outputs: string[] = [];
  let selected = -1;
  let showingOriginal = false;
  let layoutFrame: number | null = null;
  target.replaceChildren(...Array.from(element<HTMLSelectElement>('target').options, option => option.cloneNode(true)));

  function controls(): void {
    const busy = !!work || !!cancellation;
    for (const id of ['document-open', 'document-target', 'document-rotate', 'document-ocr']) {
      element<HTMLButtonElement>(id).disabled = busy || navigating || (id !== 'document-open' && !file);
    }
    pageInput.disabled = !file || saving || navigating || !!cancellation || count <= 1;
    element<HTMLButtonElement>('document-previous').disabled = pageInput.disabled || page <= 1;
    element<HTMLButtonElement>('document-next').disabled = pageInput.disabled || page >= count;
    translate.disabled = !!cancellation || (!work && (!file || navigating));
    translate.textContent = work ? '中止' : complete ? '訳し直す' : '再開';
    save.disabled = busy || navigating || !complete || !Array.from(pages.values()).some(p => p.outputs.some(Boolean));
    original.disabled = !outputs.some(Boolean);
    element<HTMLButtonElement>('document-copy').disabled = !outputs.some(Boolean);
    element('document-ocr').hidden = !pdf;
    if (document.activeElement !== pageInput || navigating) pageInput.value = String(page);
    pageInput.max = String(count);
    element('document-pages').textContent = `/ ${count}`;
  }

  function clear(): void {
    blocks = []; outputs = []; overlay.replaceChildren(); selected = -1;
    detail.hidden = true;
    element('document-source').textContent = ''; element('document-output').textContent = '';
  }

  function showDetail(index: number): void {
    selected = index; detail.hidden = false;
    element('document-source').textContent = blocks[index].text;
    element('document-output').textContent = outputs[index] ?? '';
    element('document-output').focus();
  }

  function background(block: DocumentBlock, canvas: HTMLCanvasElement): string {
    const context = canvas.getContext('2d', { willReadFrequently: true });
    if (!context) return '#fff';
    // Sample just outside the text, rather than painting white over dark pages.
    const colors: number[][] = [];
    for (const region of block.regions) {
      const y = Math.max(0, Math.min(canvas.height - 1, Math.floor(region.y * canvas.height) - 2));
      const x = Math.max(0, Math.min(canvas.width - 1, Math.floor(region.x * canvas.width)));
      const pixel = context.getImageData(x, y, 1, 1).data;
      colors.push([pixel[0], pixel[1], pixel[2]]);
    }
    const color = [0, 1, 2].map(i => colors.map(c => c[i]).sort((a, b) => a - b)[Math.floor(colors.length / 2)] ?? 255);
    return `rgb(${color.join(',')})`;
  }

  function fit(surface: HTMLCanvasElement, block: DocumentBlock, output: string, width: number, height: number, preview: boolean) {
    const context = surface.getContext('2d')!;
    const regionWidth = Math.max(1, block.width * width), regionHeight = Math.max(1, block.height * height);
    const textWidth = Math.max(1, regionWidth - 2);
    let font = Math.max(1, block.font * height * .92);
    let lines: string[] = [];
    const minimum = preview ? font * .65 : .1;
    for (;;) {
      context.font = `${font}px -apple-system, BlinkMacSystemFont, "Noto Sans CJK JP", sans-serif`;
      lines = wrapText(output, textWidth, text => context.measureText(text).width);
      if (lines.length * font * 1.2 <= regionHeight || font <= minimum) break;
      font = Math.max(minimum, preview ? font - .5 : font * .9);
    }
    const maxLines = Math.max(1, Math.floor(regionHeight / (font * 1.2)));
    const clipped = lines.length > maxLines;
    if (clipped && preview) {
      lines = lines.slice(0, maxLines);
      let last = lines[maxLines - 1];
      while (last && context.measureText(last + '…').width > textWidth) last = Array.from(last).slice(0, -1).join('');
      lines[maxLines - 1] = last + '…';
    }
    const color = background(block, surface);
    const dark = color.slice(4, -1).split(',').map(Number).reduce((a, b) => a + b, 0) < 384;
    return { regionWidth, regionHeight, font, lines, clipped, color, dark };
  }

  function layout(): void {
    layoutFrame = null;
    if (!dialog.open || !canvas.width) return;
    const width = Math.max(200, view.clientWidth - 24) * zoom;
    stage.style.width = `${width}px`;
    element('document-zoom').textContent = `${Math.round(zoom * 100)}%`;
    const height = width * canvas.height / canvas.width;
    const fragment = document.createDocumentFragment();
    for (const [index, block] of blocks.entries()) {
      if (!outputs[index]) continue;
      const { regionWidth, regionHeight, font, lines, clipped, color, dark } = fit(canvas, block, outputs[index], width, height, true);
      const button = document.createElement('button'); button.className = 'document-block';
      button.style.cssText = `left:${block.x * 100}%;top:${block.y * 100}%;width:${regionWidth}px;height:${regionHeight}px;font-size:${font}px;color:${dark ? '#fff' : '#161616'};background:${color}`;
      button.textContent = lines.join('\n'); button.title = clipped ? 'クリックして全文を表示' : 'クリックして原文と訳文を表示';
      button.setAttribute('aria-label', outputs[index]);
      button.addEventListener('click', () => showDetail(index)); fragment.append(button);
    }
    overlay.replaceChildren(fragment); overlay.hidden = showingOriginal;
  }

  function paint(): void { if (layoutFrame === null) layoutFrame = requestAnimationFrame(layout); }

  async function stop(): Promise<void> {
    generation++;
    if (cancellation) return cancellation;
    if (!work) return;
    const pending = work;
    cancellation = (async () => {
      if (nativePending) await invoke('cancel_operation').catch(() => {});
      await pending;
    })().finally(() => { cancellation = null; controls(); });
    controls(); await cancellation;
  }

  async function close(): Promise<void> {
    if (dialog.open) dialog.close();
    void invoke('set_document_open', { open: false });
    const closingPdf = pdf; pdf = null;
    const destroying = closingPdf?.destroy().catch(() => {});
    await stop(); await destroying;
    if (!dialog.open) { reset(); file = null; canvas.width = canvas.height = 0; }
  }

  function reset(): void {
    pages.clear(); rotations.clear(); ocrPages.clear(); complete = false; clear();
  }

  function run(task: (run: number) => Promise<void>): void {
    if (work || cancellation) return;
    const run = ++generation;
    work = Promise.resolve().then(() => task(run)).catch(error => {
      if (run !== generation || !dialog.open) return;
      message.textContent = String(error).includes('PasswordException') ? 'パスワード保護されたPDFです。解除したファイルを開いてください。'
        : String(error) === 'CANCELLED' ? '中止しました' : String(error).replace(/^Error: /, '');
    }).finally(() => { work = null; controls(); });
    controls();
  }

  function current(run: number): boolean { return run === generation && dialog.open; }

  function encode(canvas: HTMLCanvasElement): Promise<string> {
    return new Promise<string>((resolve, reject) => canvas.toBlob(blob => {
      if (!blob) { reject(new Error('画像を読み込めません。')); return; }
      const reader = new FileReader(); reader.onload = () => resolve(String(reader.result)); reader.onerror = () => reject(reader.error); reader.readAsDataURL(blob);
    }, 'image/png'));
  }

  async function recognize(run: number, surface: HTMLCanvasElement): Promise<DocumentBlock[]> {
    const data = await encode(surface);
    if (!current(run)) return [];
    nativePending = true;
    try {
      const result = await invoke<(Omit<DocumentBlock, 'font'>)[]>('recognize_camera', { image: data });
      return readingOrder(result.map(block => ({ ...block, font: Math.min(...block.regions.map(r => r.height)) * .9 })));
    } finally { nativePending = false; }
  }

  async function translatePage(run: number, number: number, { blocks, outputs }: PageText): Promise<void> {
    const pending = blocks.map((block, index) => ({ text: block.text, index })).filter(block => !outputs[block.index]);
    if (!pending.length) return;
    nativePending = true;
    try {
      await translateBatch(pending.map(block => block.text), target.value, true, () => current(run), event => {
        const index = pending[event.index].index;
        if (event.kind === 'started') message.textContent = `翻訳中… ${number} / ${count} ページ · ${index + 1} / ${blocks.length}`;
        if (event.kind !== 'finished' || event.truncated) return;
        outputs[index] = event.text;
        if (page !== number) return;
        if (selected === index) element('document-output').textContent = event.text;
        paint(); controls();
      }, true);
      if (current(run) && blocks.some((_, i) => !outputs[i])) throw new Error('途中で止まった訳文があります。再開してください。');
    } finally { nativePending = false; }
  }

  function display(surface: HTMLCanvasElement): void {
    canvas.width = surface.width; canvas.height = surface.height;
    canvas.getContext('2d')!.drawImage(surface, 0, 0);
    paint();
  }

  async function readPage(run: number, number: number, canvas: HTMLCanvasElement): Promise<void> {
    message.textContent = `ページを読み込み中… ${number} / ${count}`;
    const rotation = rotations.get(number) ?? 0;
    let blocks: DocumentBlock[] = [];
    if (pdf) {
      const mode = ocrPages.has(number) ? 'render' : number === page ? 'read' : 'background';
      blocks = (await pdf.page(number, canvas, rotation, mode)).blocks;
      if (current(run) && number === page && mode !== 'background') display(canvas);
    } else if (file) {
      const image = new Image(); const url = URL.createObjectURL(file);
      try {
        image.src = url; await image.decode();
        if (!current(run)) return;
        if (image.naturalWidth * image.naturalHeight > 32 * 1024 * 1024) throw new Error('画像が大きすぎます。32メガピクセル以下にしてください。');
        const scale = Math.min(1, 2048 / Math.max(image.naturalWidth, image.naturalHeight));
        const w = Math.round(image.naturalWidth * scale), h = Math.round(image.naturalHeight * scale);
        canvas.width = rotation % 180 ? h : w; canvas.height = rotation % 180 ? w : h;
        const context = canvas.getContext('2d')!;
        context.fillStyle = '#fff'; context.fillRect(0, 0, canvas.width, canvas.height);
        context.save(); context.translate(canvas.width / 2, canvas.height / 2); context.rotate(rotation * Math.PI / 180);
        context.drawImage(image, -w / 2, -h / 2, w, h); context.restore();
      } finally { URL.revokeObjectURL(url); }
    }
    if (!current(run)) return;
    if (!pdf) display(canvas);
    if (!blocks.length) {
      message.textContent = `文字を読み取り中… ${number} / ${count} ページ`;
      blocks = await recognize(run, canvas);
    }
    if (!current(run)) return;
    if (blocks.reduce((total, block) => total + block.text.length, 0) > 100_000) throw new Error('このページは文字が多すぎます。');
    pages.set(number, { blocks, outputs: [] });
  }

  function showText(): void {
    clear();
    const data = pages.get(page);
    if (data) { blocks = data.blocks; outputs = data.outputs; }
    paint(); controls();
  }

  async function processPages(run: number): Promise<void> {
    complete = false;
    const surface = document.createElement('canvas');
    const pending = new Set(Array.from({ length: count }, (_, i) => i + 1));
    let failure = '';
    while (current(run) && pending.size) {
      const number = pending.has(page) ? page : pending.values().next().value!;
      pending.delete(number);
      try {
        if (!pages.has(number)) await readPage(run, number, surface);
        if (!current(run)) return;
        if (number === page) showText();
        await translatePage(run, number, pages.get(number)!);
      } catch (error) {
        if (!current(run) || String(error) === 'CANCELLED') throw error;
        failure ||= `${number} ページ目 · ${String(error).replace(/^Error: /, '')}`;
      }
    }
    if (!current(run)) return;
    if (failure) throw new Error(failure);
    complete = true;
    message.textContent = Array.from(pages.values()).some(p => p.blocks.length) ? '翻訳完了' : '文字が見つかりませんでした';
  }

  function redraw(surface: HTMLCanvasElement, { blocks, outputs }: PageText): void {
    const context = surface.getContext('2d')!;
    const { width, height } = surface;
    for (const [index, block] of blocks.entries()) {
      const { regionWidth, regionHeight, lines, color, dark } = fit(surface, block, outputs[index], width, height, false);
      const x = block.x * width, y = block.y * height;
      context.save();
      // Cover antialiased edges with an opaque, pixel-aligned background.
      context.fillStyle = color;
      context.fillRect(Math.floor(x), Math.floor(y), Math.ceil(x + regionWidth) - Math.floor(x), Math.ceil(y + regionHeight) - Math.floor(y));
      context.beginPath(); context.rect(x, y, regionWidth, regionHeight); context.clip();
      context.fillStyle = dark ? '#fff' : '#161616'; context.textBaseline = 'middle';
      const step = regionHeight / lines.length;
      lines.forEach((line, i) => context.fillText(line, x, y + (i + .5) * step, regionWidth));
      context.restore();
    }
  }

  async function exportFile(run: number): Promise<void> {
    const surface = document.createElement('canvas');
    let path: string | null = null;
    try {
      for (let number = 1; number <= count; number++) {
        message.textContent = `保存中… ${number} / ${count} ページ`;
        let size = null;
        if (pdf) size = (await pdf.page(number, surface, rotations.get(number) ?? 0, 'render')).size;
        else {
          surface.width = canvas.width; surface.height = canvas.height;
          surface.getContext('2d')!.drawImage(canvas, 0, 0);
        }
        if (!current(run)) return;
        redraw(surface, pages.get(number)!);
        const image = await encode(surface);
        if (!current(run)) return;
        path = await invoke<string | null>('export_document_page', { page: { name: file!.name, number, count, size, image } });
        if (!current(run)) return;
      }
      if (!path) throw new Error('保存できませんでした。');
      message.textContent = `保存しました · ${path}`;
    } finally {
      saving = false;
      if (!path) await invoke('cancel_document_export');
    }
  }

  function openFile(chosen: File): void {
    if (!available() || work || cancellation || navigating) return;
    if (!dialog.open) {
      target.value = element<HTMLSelectElement>('target').value;
      dialog.showModal(); void invoke('set_document_open', { open: true });
    }
    file = null; page = count = 1; zoom = 1; reset(); canvas.width = canvas.height = 0;
    run(async run => {
      await pdf?.destroy(); pdf = null;
      if (!current(run)) return;
      if (!/\.(pdf|png|jpe?g|webp)$/i.test(chosen.name)) throw new Error('PDF・PNG・JPEG・WebPを開けます。');
      if (chosen.size > 64 * 1024 * 1024) throw new Error('ファイルは64 MB以下にしてください。');
      showingOriginal = false; original.setAttribute('aria-pressed', 'false');
      element('document-title').textContent = chosen.name;
      message.textContent = 'ファイルを開いています…';
      if (/\.pdf$/i.test(chosen.name)) {
        const { LocalPdf } = await import('./document-pdf');
        if (!current(run)) return;
        const data = await chosen.arrayBuffer();
        if (!current(run)) return;
        pdf = new LocalPdf(data); count = await pdf.count();
      }
      if (current(run)) { file = chosen; controls(); await processPages(run); }
    });
  }

  async function changePage(next: number): Promise<void> {
    if (!pdf || saving || cancellation || navigating) return;
    if (!Number.isInteger(next) || next < 1 || next > count || next === page) { pageInput.value = String(page); return; }
    const source = pdf;
    navigating = true; controls();
    try {
      const surface = document.createElement('canvas');
      await source.page(next, surface, rotations.get(next) ?? 0, 'render');
      if (source !== pdf || !dialog.open) return;
      page = next; view.scrollTop = 0; display(surface); showText();
    } catch (error) {
      if (source === pdf && dialog.open) message.textContent = String(error);
    } finally { navigating = false; controls(); }
  }

  function restart(): void {
    for (const data of pages.values()) data.outputs = [];
    showText(); run(processPages);
  }

  element('document-button').addEventListener('click', () => { if (available()) input.click(); });
  element('document-open').addEventListener('click', () => input.click());
  input.addEventListener('change', () => { const chosen = input.files?.[0]; input.value = ''; if (chosen) openFile(chosen); });
  for (const name of ['dragover', 'drop']) document.addEventListener(name, event => {
    const drag = event as DragEvent;
    if (!drag.dataTransfer?.types.includes('Files')) return;
    event.preventDefault();
    if (!available() || work || cancellation || navigating) { drag.dataTransfer.dropEffect = 'none'; return; }
    drag.dataTransfer.dropEffect = 'copy';
    if (name === 'drop') {
      if (drag.dataTransfer.files.length !== 1) { if (dialog.open) message.textContent = 'ファイルを1つずつ開いてください。'; return; }
      openFile(drag.dataTransfer.files[0]);
    }
  });
  element('document-close').addEventListener('click', () => { void close(); });
  dialog.addEventListener('cancel', event => { event.preventDefault(); void close(); });
  element('document-previous').addEventListener('click', () => changePage(page - 1));
  element('document-next').addEventListener('click', () => changePage(page + 1));
  pageInput.addEventListener('change', () => changePage(Number(pageInput.value)));
  target.addEventListener('change', restart);
  save.addEventListener('click', () => { saving = true; run(exportFile); });
  element('document-rotate').addEventListener('click', () => {
    rotations.set(page, ((rotations.get(page) ?? 0) + 90) % 360);
    pages.delete(page); showText(); run(processPages);
  });
  element('document-ocr').addEventListener('click', () => {
    ocrPages.add(page); pages.delete(page); showText(); run(processPages);
  });
  original.addEventListener('click', () => { showingOriginal = !showingOriginal; original.setAttribute('aria-pressed', String(showingOriginal)); overlay.hidden = showingOriginal; });
  translate.addEventListener('click', () => {
    if (work) { void stop().then(() => { message.textContent = '中止しました'; }); return; }
    if (complete) restart(); else run(processPages);
  });
  for (const [id, amount] of [['document-zoom-out', -.25], ['document-zoom-in', .25]] as const) element(id).addEventListener('click', () => { zoom = Math.max(.5, Math.min(3, zoom + amount)); paint(); });
  element('document-zoom').addEventListener('click', () => { zoom = 1; paint(); });
  element('document-detail-close').addEventListener('click', () => { detail.hidden = true; selected = -1; });
  element('document-copy').addEventListener('click', async () => {
    try { await invoke('write_clipboard', { text: outputs.filter(Boolean).join('\n\n') }); message.textContent = 'このページの訳文をコピーしました'; }
    catch (error) { message.textContent = String(error); }
  });
  window.addEventListener('resize', paint);
  return { close, get active() { return dialog.open || !!work || !!cancellation; } };
}
