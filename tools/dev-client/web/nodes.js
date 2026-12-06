export function startNodes({ api, explain, createWorkbench }) {
  const get = (id) => document.getElementById(id);
  const picker = get('node-select');
  const remove = get('remove-node');
  const mount = get('node-workbench');
  const empty = get('no-target');
  const directory = get('import-directory');
  const manualForm = get('manual-form');
  const endpointInput = get('manual-endpoint');
  const plaintextWarning = get('plaintext-warning');
  const tokenInput = get('manual-token');
  const manualNotice = get('manual-notice');
  const importForm = get('import-form');
  const filePicker = get('import-file');
  const nameInput = get('import-name');
  const listFiles = get('load-files');
  const add = get('submit-import');
  const nodeNotice = get('node-notice');
  const importNotice = get('import-notice');
  const workbenches = new Map();
  let nodes = [];
  let methods = [];
  let selected = null;
  let initialized = false;
  let latestView = 0;
  let removing = false;
  let loadingFiles = false;
  let importing = false;
  let listSignature;

  function updateChooser() {
    const signature = JSON.stringify(nodes);
    if (listSignature !== signature) {
      listSignature = signature;
      picker.replaceChildren(new Option('请选择节点', ''), ...nodes.map(({ id, name, connected }) =>
        new Option(`${name} · ${connected ? '已连接' : '未连接'}`, id)));
    }
    picker.value = selected ?? '';
    picker.disabled = !nodes.length;
    remove.disabled = removing || !nodes.find(({ id }) => id === selected)?.removable;
  }

  function choose(id) {
    const target = nodes.find((node) => node.id === id);
    if (selected !== (target?.id ?? null)) workbenches.get(selected)?.deactivate();
    selected = target?.id ?? null;
    updateChooser();
    if (!target) {
      mount.replaceChildren();
      mount.hidden = true;
      empty.hidden = false;
      empty.textContent = nodes.length ? '未选择请求目标；请从节点列表重新选择。' : '尚未添加节点。请打开“添加节点”，填写接入信息或导入已有文件。';
      return null;
    }
    if (!workbenches.has(id)) workbenches.set(id, createWorkbench(target, methods));
    const board = workbenches.get(id);
    // 整个表单留在各自的工作区；切换不复制草稿，也不会发送业务请求。
    mount.replaceChildren(board.root);
    mount.hidden = false;
    empty.hidden = true;
    return board;
  }

  async function loadView() {
    const ticket = ++latestView;
    const id = selected;
    const board = workbenches.get(id);
    const revision = board?.revision();
    try {
      const view = await api('view', { nodeId:id });
      if (ticket !== latestView) return;
      directory.textContent = view.importDirectory;
      methods = view.methods;
      nodes = view.nodes;
      const present = new Set(nodes.map((node) => node.id));
      for (const [key, entry] of workbenches) if (!present.has(key)) {
        entry.deactivate();
        workbenches.delete(key);
      }
      if (!initialized) {
        initialized = true;
        nodeNotice.textContent = '';
        const initial = choose(nodes.find((node) => !node.removable)?.id);
        if (initial && view.snapshot) initial.applySnapshot(view.snapshot, initial.revision());
      } else if (id && !present.has(id)) {
        choose(null);
        nodeNotice.textContent = '所选节点已移除，或客户端已重启；请重新选择，未切换到其他节点。';
      } else if (board && id === selected && view.snapshot) {
        board.applySnapshot(view.snapshot, revision);
      } else if (!selected) {
        empty.textContent = nodes.length ? '请选择当前请求目标。' : '尚未添加节点。请打开“添加节点”，填写接入信息或导入已有文件。';
      }
      updateChooser();
    } catch {
      if (ticket !== latestView) return;
      const problem = { phase:'local', reason:'请检查本地客户端进程是否仍在运行' };
      if (board) board.applySnapshot({ connected:false, problem }, revision);
      else nodeNotice.textContent = explain(problem);
    }
  }

  async function poll() {
    await loadView();
    setTimeout(poll, 2000);
  }

  picker.addEventListener('change', () => {
    nodeNotice.textContent = '';
    choose(picker.value);
    void loadView();
  });

  remove.addEventListener('click', async () => {
    const target = nodes.find(({ id }) => id === selected);
    if (!target?.removable || removing) return;
    if (!window.confirm(`从本机移除「${target.name}」？手填的接入信息会一并删除；导入时使用的原文件不会删除。远端节点不会停止。`)) return;
    removing = true;
    updateChooser();
    try {
      const { problem } = await api(`nodes/${target.id}/remove`);
      if (problem) nodeNotice.textContent = explain(problem);
      else {
        nodes = nodes.filter(({ id }) => id !== target.id);
        workbenches.get(target.id)?.deactivate();
        workbenches.delete(target.id);
        if (selected === target.id) choose(null);
        nodeNotice.textContent = '已从本机移除节点；远端节点不受影响。';
      }
    } catch {
      nodeNotice.textContent = '未收到移除回执，请核对节点列表后再决定是否重试。';
    } finally {
      removing = false;
      updateChooser();
      void loadView();
    }
  });

  function updateImportControls() {
    for (const field of manualForm.elements) field.disabled = importing;
    listFiles.disabled = loadingFiles || importing;
    add.disabled = loadingFiles || importing || !filePicker.value;
    filePicker.disabled = loadingFiles || importing;
    nameInput.disabled = importing;
  }

  async function loadImportFiles(report = true) {
    if (loadingFiles || importing) return;
    loadingFiles = true;
    const prior = filePicker.value;
    updateImportControls();
    try {
      const { value, problem } = await api('import-files');
      const files = value ?? [];
      filePicker.replaceChildren(new Option(files.length ? '请选择导出文件' : '没有可用导出文件', ''),
        ...files.map((file) => new Option(file, file)));
      if (files.includes(prior)) filePicker.value = prior;
      if (report) importNotice.textContent = problem ? explain(problem) : files.length ? '' : '请将安全导出的 JSON 文件放入上方目录后，再刷新可用文件。';
    } catch {
      if (report) importNotice.textContent = '无法读取可用文件，请检查本地客户端。';
    } finally {
      loadingFiles = false;
      updateImportControls();
    }
  }

  get('add-node').addEventListener('toggle', (event) => {
    if (!event.target.open) tokenInput.value = '';
  });
  window.addEventListener('pagehide', () => {
    tokenInput.value = '';
    workbenches.get(selected)?.deactivate();
  });
  get('file-import').addEventListener('toggle', (event) => {
    if (event.target.open) {
      tokenInput.value = '';
      void loadImportFiles();
    }
  });
  listFiles.addEventListener('click', () => void loadImportFiles());
  filePicker.addEventListener('change', updateImportControls);
  function showPlaintextWarning() {
    plaintextWarning.hidden = !/^http:\/\//i.test(endpointInput.value.trim());
  }
  endpointInput.addEventListener('input', showPlaintextWarning);
  showPlaintextWarning();
  async function register(form, notice, send) {
    if (importing) return;
    importing = true;
    updateImportControls();
    notice.textContent = '正在连接节点并验证令牌…';
    try {
      const { problem } = await send();
      notice.textContent = problem ? explain(problem) : '已添加并保存；请在节点列表中选择它。当前请求目标未改变。';
      if (!problem) {
        form.reset();
        showPlaintextWarning();
        void loadView();
      }
    } catch {
      notice.textContent = '未收到添加回执，请先核对节点列表再重试。';
      void loadView();
    } finally {
      importing = false;
      updateImportControls();
    }
  }

  manualForm.addEventListener('submit', (event) => {
    event.preventDefault();
    void register(manualForm, manualNotice, () => {
      // 令牌只用于这一次同源请求，不写入草稿、浏览器存储或回执。
      try {
        return api('nodes/manual', {
          name:get('manual-name').value.trim(), endpoint:endpointInput.value.trim(),
          fingerprint:get('manual-fingerprint').value.trim() || null, token:tokenInput.value,
        });
      } finally { tokenInput.value = ''; }
    });
  });
  importForm.addEventListener('submit', (event) => {
    event.preventDefault();
    if (loadingFiles || !filePicker.value) return;
    void register(importForm, importNotice, () => api('nodes/import', { name:nameInput.value, file:filePicker.value }));
  });
  void poll();
}
