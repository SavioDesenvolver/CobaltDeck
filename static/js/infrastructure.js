'use strict';

// Data Center Mode (backend Rust). Em um backend sem a API v1, a navegação
// permanece oculta e esta página informa a indisponibilidade sem simular dados.
(() => {
  const $ = (sel, el = document) => el.querySelector(sel);
  const $$ = (sel, el = document) => Array.from(el.querySelectorAll(sel));
  const CD = () => window.CD;
  const esc = (value) => CD().esc(value);
  const api = (path, options) => CD().api(path, options);
  let activeRoot = null;
  let activeParams = new URLSearchParams();
  let currentRole = 'admin';
  let currentNodeId = null;
  let cache = { nodes: [], overview: null };

  const ROLE_RANK = { viewer: 1, operator: 2, admin: 3 };
  const can = (minimum) => (ROLE_RANK[currentRole] || 1) >= (ROLE_RANK[minimum] || 1);

  const STATUS = {
    online: { label: 'Online', className: 'ok' },
    offline: { label: 'Offline', className: 'bad' },
    degraded: { label: 'Dados antigos', className: 'warn' },
    unknown: { label: 'Desconhecido', className: 'unknown' },
    disabled: { label: 'Desabilitado', className: 'unknown' },
  };

  const POWER_LABEL = {
    on: { label: 'Ligado', className: 'ok' },
    off: { label: 'Desligado', className: 'unknown' },
    unknown: { label: 'Desconhecido', className: 'unknown' },
  };

  const SEVERITY = {
    info: { label: 'Info', className: 'ok' },
    warning: { label: 'Atenção', className: 'warn' },
    error: { label: 'Erro', className: 'bad' },
  };

  function statusBadge(status) {
    const item = STATUS[status] || STATUS.unknown;
    return `<span class="infra-status ${item.className}"><i></i>${item.label}</span>`;
  }

  function powerBadge(status) {
    const item = POWER_LABEL[status] || POWER_LABEL.unknown;
    return `<span class="infra-status ${item.className}"><i></i>${item.label}</span>`;
  }

  function severityBadge(severity) {
    const item = SEVERITY[severity] || SEVERITY.info;
    return `<span class="infra-status ${item.className}"><i></i>${item.label}</span>`;
  }

  function fmtDate(secs) {
    if (!secs) return '—';
    try { return new Date(secs * 1000).toLocaleString('pt-BR'); } catch { return '—'; }
  }

  function fmtRelative(secs) {
    if (!secs) return '—';
    const age = Math.max(0, Math.round(Date.now() / 1000 - Number(secs)));
    if (age < 5) return 'Agora';
    return `Há ${CD().fmtUptime(age)}`;
  }

  function lastContact(node) {
    if (node.kind === 'master') return 'Agora, pelo Master';
    if (!node.agent?.last_seen) return 'Nunca';
    const age = Number(node.last_seen_age_secs || 0);
    if (age < 5) return 'Agora';
    return `Há ${CD().fmtUptime(age)}`;
  }

  function provisioningSummary(node) {
    const p = node.provisioning;
    if (!p) return '';
    const parts = [];
    if (p.method === 'ssh') parts.push('Instalado por SSH');
    else if (p.method === 'imported') parts.push('Importado de outro painel');
    if (p.ssh_user) parts.push(`SSH ${p.ssh_user}${p.ssh_port ? `:${p.ssh_port}` : ''}`);
    if (p.agent_installed) parts.push('Agent instalado');
    if (p.panel_found) parts.push(`Painel existente${p.panel_path ? ` em ${p.panel_path}` : ''}`);
    if (p.imported_nodes) parts.push(`${Number(p.imported_nodes)} servidor(es) importado(s)`);
    return parts.join(' · ');
  }

  function provisioningOrigin(node) {
    const p = node.provisioning;
    if (!p || node.kind === 'master') return '';
    if (p.method === 'imported') return '<span class="infra-cap">importado</span>';
    if (p.method === 'ssh') return '<span class="infra-cap">via SSH</span>';
    return '';
  }

  function capabilities(node) {
    if (!node.capabilities?.length) return '<span class="muted">Ainda não detectadas</span>';
    return node.capabilities.map((cap) => `<span class="infra-cap">${esc(cap)}</span>`).join(' ');
  }

  function tabButton(label, value, active, attr = 'data-main-tab') {
    return `<button type="button" class="infra-tab${active === value ? ' active' : ''}" ${attr}="${esc(value)}">${esc(label)}</button>`;
  }

  function hashFor({ node = null, tab = 'nodes', ntab = 'overview' } = {}) {
    const params = new URLSearchParams();
    if (tab && tab !== 'nodes') params.set('tab', tab);
    if (node) {
      params.set('node', node);
      if (ntab && ntab !== 'overview') params.set('ntab', ntab);
    }
    const query = params.toString();
    return `#/infrastructure${query ? `?${query}` : ''}`;
  }

  function go(params) {
    location.hash = hashFor(params);
  }

  function confirmDialog({ title, message, confirmLabel = 'Confirmar', danger = false }) {
    return new Promise((resolve) => {
      const body = CD().openModal({
        title,
        html: `<p>${esc(message)}</p><p class="form-error" id="infra-confirm-error"></p>
          <div class="infra-modal-actions">
            <button type="button" class="btn ghost" id="infra-confirm-cancel">Cancelar</button>
            <button type="button" class="btn ${danger ? 'infra-danger' : 'primary'}" id="infra-confirm-ok">${esc(confirmLabel)}</button>
          </div>`,
      });
      const modal = $('#modal');
      let settled = false;
      const finish = (value) => {
        if (settled) return;
        settled = true;
        observer.disconnect();
        resolve(value);
      };
      const observer = new MutationObserver(() => {
        if (modal.hidden) finish(false);
      });
      observer.observe(modal, { attributes: true, attributeFilter: ['hidden'] });
      $('#infra-confirm-cancel', body).addEventListener('click', () => CD().closeModal());
      $('#infra-confirm-ok', body).addEventListener('click', () => {
        finish(true);
        CD().closeModal();
      });
    });
  }

  async function reload(params) {
    if (activeRoot && document.contains(activeRoot)) {
      await render(activeRoot, params || activeParams);
    }
  }

  function renderDisabled(root) {
    root.innerHTML = `
      <section class="panel">
        <h2>Gerenciamento de servidores está desativado</h2>
        <p class="muted">O CobaltDeck continua funcionando normalmente como painel deste servidor. Nenhum Agent ou servidor remoto é necessário.</p>
        <p class="muted">Ao ativar, você pode adicionar outros servidores informando apenas o acesso SSH: o painel instala o Agent e importa os dados de um CobaltDeck que já exista neles. Desativar depois não apaga os cadastros.</p>
        <div><button type="button" class="btn primary" id="infra-enable">Ativar gerenciamento de servidores</button></div>
      </section>`;
    $('#infra-enable', root).addEventListener('click', async (event) => {
      const button = event.currentTarget;
      button.disabled = true;
      try {
        await api('/api/v1/infrastructure/config', {
          method: 'PATCH',
          body: JSON.stringify({ enabled: true }),
        });
        CD().setInfrastructure(true);
        CD().toast('Gerenciamento de servidores ativado.');
        await reload();
      } catch (error) {
        button.disabled = false;
        CD().toast(error.message, true);
      }
    });
  }

  // ---------------------------------------------------------------------
  // Nodes
  // ---------------------------------------------------------------------

  function nodeRow(node) {
    const id = esc(node.id);
    const version = node.agent?.version ? `<span class="infra-node-version">${esc(node.agent.version)}</span>` : '';
    const connectors = Object.entries(node.connectors || {})
      .filter(([key, value]) => key !== 'console' && value)
      .map(([key]) => `<span class="infra-cap">${esc(key)}</span>`)
      .join(' ');
    const failed = node.provisioning?.last_error
      ? '<span class="infra-cap infra-cap-bad" title="Última tentativa de instalação falhou">falha na instalação</span>'
      : '';
    return `<tr>
      <td><div class="infra-node-name"><b>${esc(node.name)}</b>${version}${provisioningOrigin(node)}${failed}</div><code>${id}</code></td>
      <td>${node.kind === 'master' ? '<span class="muted">Este Master</span>' : esc(node.address || '—')}</td>
      <td>${esc(node.platform || '—')}</td>
      <td>${statusBadge(node.status)}</td>
      <td><div class="infra-caps">${capabilities(node)}${connectors ? `<span class="infra-caps-sep"></span>${connectors}` : ''}</div></td>
      <td>${esc(lastContact(node))}</td>
      <td><div class="infra-row-actions"><button type="button" class="btn ghost infra-open" data-open-node="${id}">Abrir</button></div></td>
    </tr>`;
  }

  function metricsHtml(node, local) {
    const m = node.metrics_summary;
    if (!m) return '';
    const ramPct = m.ram_total ? CD().nf1.format((m.ram_used / m.ram_total) * 100) : '—';
    return `<div>
      <h3>Última coleta</h3>
      <div class="infra-node-metrics">
        <div><span>CPU</span><b>${m.cpu_pct == null ? '—' : `${CD().nf1.format(m.cpu_pct)}%`}</b></div>
        <div><span>RAM</span><b>${CD().fmtBytes(m.ram_used)} / ${CD().fmtBytes(m.ram_total)}</b><small>${ramPct}%</small></div>
        <div><span>Storage reportado</span><b>${m.disks ? `${CD().fmtBytes(m.storage_used_bytes)} / ${CD().fmtBytes(m.storage_total_bytes)}` : '—'}</b><small>${Number(m.disks || 0)} filesystems</small></div>
        <div><span>Rede</span><b>↑ ${CD().fmtBytes(m.net_up_bps)}/s</b><small>↓ ${CD().fmtBytes(m.net_down_bps)}/s</small></div>
      </div>
      <p class="muted">Coletado em ${esc(fmtDate(m.received_at))}${node.status === 'online' ? '' : ' · dados antigos, não representam o estado atual'}.</p>
    </div>`;
  }

  function nodeHeader(node) {
    const isLocal = node.kind === 'master';
    return `<div class="panel-head-row">
        <div>
          <h2>${esc(node.name)}</h2>
          <p class="muted">${esc(node.address || 'Este Master')} · <code>${esc(node.id)}</code></p>
        </div>
        <div class="infra-detail-status">${statusBadge(node.status)}${isLocal ? '<span class="infra-cap">Servidor local (Master)</span>' : ''}</div>
      </div>
      <nav class="infra-tabs infra-tabs-inner" aria-label="Seções do servidor">
        ${tabButton('Resumo', 'overview', activeParams.get('ntab') || 'overview', 'data-node-tab')}
        ${tabButton('Cargas', 'workloads', activeParams.get('ntab') || 'overview', 'data-node-tab')}
        ${tabButton('Armazenamento', 'storage', activeParams.get('ntab') || 'overview', 'data-node-tab')}
        ${tabButton('Energia', 'power', activeParams.get('ntab') || 'overview', 'data-node-tab')}
        ${tabButton('Conexões', 'connections', activeParams.get('ntab') || 'overview', 'data-node-tab')}
      </nav>
      <div id="infra-node-tab" class="infra-node-tab"><div class="skeleton"></div></div>`;
  }

  function overviewTab(node, local) {
    const isLocal = node.kind === 'master';
    const p = node.provisioning || {};
    const agentText = isLocal
      ? 'As métricas deste servidor são coletadas pelo próprio Master. Nenhum Agent é necessário.'
      : node.agent?.last_seen
        ? `Agent ${esc(node.agent.version || 'versão não informada')}; último contato em ${esc(fmtDate(node.agent.last_seen))}.`
        : 'Nenhum Agent conectado ainda. Use “Instalar Agent automaticamente” informando o acesso SSH, ou gere um enrollment manual. O Agent faz push HTTPS ao Master, sem abrir porta de entrada no servidor.';
    const provisioningInfo = !isLocal && node.provisioning ? `
      <div class="infra-provision-box">
        <h3>Instalação e dados importados</h3>
        <p class="muted">${esc(provisioningSummary(node) || 'Sem detalhes de instalação.')}</p>
        ${p.last_error ? `<p class="note warn">Última tentativa falhou: ${esc(p.last_error)}</p>` : ''}
        ${p.panel_found ? `<p class="note ok-note">Painel CobaltDeck encontrado neste servidor${p.panel_path ? ` em <code>${esc(p.panel_path)}</code>` : ''}${p.panel_service ? ` (serviço ${esc(p.panel_service)})` : ''}. Os dados existentes foram preservados.</p>` : ''}
        ${p.panel_settings ? `<p class="muted">Resumo de configurações lidas do painel existente: ${Object.entries(p.panel_settings).map(([key, value]) => `<code>${esc(key)}</code>=${esc(value)}`).join(', ')}</p>` : ''}
      </div>` : '';
    return `
      <div class="panel-head-row"><h3>Resumo do servidor</h3>${statusBadge(node.status)}</div>
      <dl class="infra-details">
        <div><dt>Identificador</dt><dd><code>${esc(node.id)}</code></dd></div>
        <div><dt>Endereço</dt><dd>${esc(node.address || 'Este Master')}</dd></div>
        <div><dt>Plataforma</dt><dd>${esc(node.platform || '—')}</dd></div>
        <div><dt>Último contato</dt><dd>${esc(lastContact(node))}</dd></div>
        <div><dt>Cadastrado em</dt><dd>${esc(fmtDate(node.created_at))}</dd></div>
        <div><dt>Atualizado em</dt><dd>${esc(fmtDate(node.updated_at))}</dd></div>
      </dl>
      ${metricsHtml(node, local)}
      ${provisioningInfo}
      <div><h3>Capacidades</h3><div class="infra-caps">${capabilities(node)}</div></div>
      <p class="note">${agentText}</p>
      <p class="note">Cargas, energia e consoles aparecem somente quando o conector correspondente estiver habilitado e respondendo neste servidor.</p>
      <div class="infra-actions">
        ${can('admin') ? `<button type="button" class="btn ghost" data-edit-node="${esc(node.id)}">Editar cadastro</button>
        ${isLocal ? '' : `<button type="button" class="btn ghost" data-toggle-node="${esc(node.id)}">${node.enabled ? 'Desabilitar' : 'Habilitar'}</button>
        <button type="button" class="btn infra-danger" data-delete-node="${esc(node.id)}">Remover servidor</button>`}` : ''}
        ${can('admin') ? `<button type="button" class="btn ghost" data-test-node="${esc(node.id)}">Verificar contato</button>` : ''}
        ${!isLocal && can('admin') ? `<button type="button" class="btn primary" data-provision-node="${esc(node.id)}">${node.agent?.last_seen ? 'Reinstalar Agent automaticamente' : 'Instalar Agent automaticamente'}</button>
        <button type="button" class="btn ghost" data-enroll-node="${esc(node.id)}">Enrollment manual</button>` : ''}
        ${isLocal && can('admin') ? `<button type="button" class="btn primary" data-edit-connections="${esc(node.id)}">Configurar conexões</button>` : ''}
      </div>`;
  }

  function workloadRuntime(item) {
    if (item.runtime) return item.runtime;
    if (item.libvirt_id !== undefined || item.node === 'libvirt') return 'libvirt';
    return 'proxmox';
  }

  function workloadActions(item, runtime) {
    const state = String(item.state || item.status || '').toLowerCase();
    const running = state.includes('running') || state.includes('up') || state === 'on';
    const paused = state.includes('pause');
    const actions = [];
    if (runtime === 'docker') {
      if (!running) actions.push(['start', 'Iniciar']);
      if (running) actions.push(['stop', 'Parar'], ['restart', 'Reiniciar']);
      if (running && !paused) actions.push(['pause', 'Pausar']);
      if (paused) actions.push(['unpause', 'Retomar']);
    } else if (runtime === 'proxmox') {
      if (!running) actions.push(['start', 'Iniciar']);
      if (running) actions.push(['shutdown', 'Desligar'], ['reboot', 'Reiniciar'], ['stop', 'Parar à força']);
    } else {
      if (!running) actions.push(['start', 'Iniciar']);
      if (running) actions.push(['shutdown', 'Desligar'], ['reboot', 'Reiniciar'], ['destroy', 'Destruir']);
    }
    return actions;
  }

  function workloadRow(item) {
    const runtime = workloadRuntime(item);
    let target = {};
    if (runtime === 'docker') {
      target = { workload_id: item.external_id || item.id, runtime };
    } else if (runtime === 'libvirt') {
      target = { workload_id: item.name, runtime };
    } else {
      target = {
        workload_id: item.external_id || item.name,
        runtime,
        cluster_node: item.node,
        vmid: item.external_id,
        kind: item.kind === 'lxc' ? 'lxc' : 'qemu',
      };
    }
    const actions = workloadActions(item, runtime)
      .map(([action, label]) => `<button type="button" class="btn ghost infra-mini" data-workload-action="${esc(action)}" data-workload='${esc(JSON.stringify(target))}'>${esc(label)}</button>`)
      .join(' ');
    const remoteLibvirt = runtime === 'libvirt' && currentNodeId !== 'local';
    const actionCell = remoteLibvirt
      ? '<span class="muted" title="O Master não abre SSH nem socket libvirt remoto. Use Proxmox via API ou o servidor local.">libvirt remoto indisponível</span>'
      : can('operator')
        ? actions
        : '<span class="muted">Somente leitura</span>';
    const consoleButton = runtime !== 'docker'
      ? `<button type="button" class="btn ghost infra-mini" data-console='${esc(JSON.stringify({ node: currentNodeId, runtime, workload_id: item.name || item.external_id }))}'>Console</button>`
      : `<button type="button" class="btn ghost infra-mini" data-logs='${esc(JSON.stringify({ node: currentNodeId, runtime, workload_id: item.external_id || item.id }))}'>Logs</button>`;
    return `<tr>
      <td><div class="infra-node-name"><b>${esc(item.name || item.id)}</b><span class="infra-node-version">${esc(runtime)}</span></div>
        <code>${esc(item.external_id || item.name || '')}</code></td>
      <td>${esc(item.kind || '—')}${item.image ? `<br><span class="muted">${esc(item.image)}</span>` : ''}</td>
      <td>${esc(item.node || '—')}</td>
      <td>${statusBadge(String(item.state || item.status || '').toLowerCase().includes('running') ? 'online' : 'unknown')} <span class="muted">${esc(item.state || item.status || '—')}</span></td>
      <td>${item.cpu_pct == null ? '—' : `${CD().nf1.format(item.cpu_pct)}%`}</td>
      <td>${item.mem_used == null ? '—' : `${CD().fmtBytes(item.mem_used)}${item.mem_limit ? ` / ${CD().fmtBytes(item.mem_limit)}` : ''}`}</td>
      <td><div class="infra-row-actions">${actionCell} ${consoleButton}</div></td>
    </tr>`;
  }

  function connectorNotice(name, entry) {
    if (!entry) {
      return `<p class="note">Conector <b>${esc(name)}</b> não está habilitado neste servidor.</p>`;
    }
    if (entry.available === false) {
      return `<p class="note warn"><b>${esc(name)}</b> indisponível: ${esc(entry.error || 'sem detalhe informado')}</p>`;
    }
    return `<p class="note ok-note"><b>${esc(name)}</b> disponível${entry.source === 'agent' ? ' (dados enviados pelo Agent)' : ''}.</p>`;
  }

  function workloadsTab(data) {
    const connectors = data.connectors || {};
    const notes = (data.notes || []).map((note) => `<p class="note warn">${esc(note)}</p>`).join('');
    const vmRows = (data.vms || []).map(workloadRow).join('');
    const containerRows = (data.containers || []).map(workloadRow).join('');
    const operations = (data.operations || []).slice().reverse().slice(0, 8);
    return `
      <div class="infra-connector-notes">
        ${connectorNotice('Docker', connectors.docker)}
        ${connectorNotice('Proxmox', connectors.proxmox)}
        ${connectorNotice('libvirt', connectors.libvirt)}
        ${notes}
      </div>
      <div class="panel-head-row"><h3>Máquinas virtuais</h3><span class="muted">${(data.vms || []).length} encontradas</span></div>
      ${vmRows ? `<div class="infra-table-wrap"><table class="infra-table"><thead><tr><th>Nome</th><th>Tipo/imagem</th><th>Host</th><th>Estado</th><th>CPU</th><th>RAM</th><th>Ações</th></tr></thead><tbody>${vmRows}</tbody></table></div>` : '<p class="note">Nenhuma VM reportada pelos conectores habilitados.</p>'}
      <div class="panel-head-row"><h3>Containers</h3><span class="muted">${(data.containers || []).length} encontrados</span></div>
      ${containerRows ? `<div class="infra-table-wrap"><table class="infra-table"><thead><tr><th>Nome</th><th>Tipo/imagem</th><th>Host</th><th>Estado</th><th>CPU</th><th>RAM</th><th>Ações</th></tr></thead><tbody>${containerRows}</tbody></table></div>` : '<p class="note">Nenhum container reportado. Em servidores remotos, o Agent precisa estar instalado com acesso ao Docker local.</p>'}
      ${operations.length ? `<h3>Últimas operações</h3><div class="infra-events">${operations.map((item) => `<div class="infra-event"><span>${item.ok ? '✓' : '✕'}</span><div><b>${esc(item.id)}</b><p>${esc(item.detail || '')}</p><small>${esc(fmtDate(item.finished_at))}</small></div></div>`).join('')}</div>` : ''}
      <p class="note">Ações são executadas pelo Master quando o conector é local. Em servidores remotos, a operação entra numa fila tipada entregue no próximo contato do Agent; o resultado aparece acima. Nenhuma porta Docker, SSH ou VNC é exposta.</p>`;
  }

  function storageTab(data) {
    const storage = data.storage || {};
    const proxmox = Array.isArray(storage.proxmox) ? storage.proxmox : [];
    const dockerVolumes = Array.isArray(storage.docker_volumes) ? storage.docker_volumes : [];
    const dockerNetworks = Array.isArray(storage.docker_networks) ? storage.docker_networks : [];
    const libvirt = storage.libvirt || {};
    return `
      <h3>Storage Proxmox</h3>
      ${proxmox.length ? `<div class="infra-table-wrap"><table class="infra-table"><thead><tr><th>Host</th><th>Storage</th><th>Tipo</th><th>Total</th><th>Usado</th><th>Disponível</th></tr></thead><tbody>${proxmox.map((item) => `<tr><td>${esc(item.node || '—')}</td><td>${esc(item.name || '—')}</td><td>${esc(item.type || '—')}</td><td>${item.total == null ? '—' : CD().fmtBytes(item.total)}</td><td>${item.used == null ? '—' : CD().fmtBytes(item.used)}</td><td>${item.available == null ? '—' : CD().fmtBytes(item.available)}</td></tr>`).join('')}</tbody></table></div>` : '<p class="note">Nenhum storage Proxmox reportado.</p>'}
      <h3>Volumes Docker</h3>
      ${dockerVolumes.length ? `<div class="infra-table-wrap"><table class="infra-table"><thead><tr><th>Nome</th><th>Driver</th><th>Montagem</th></tr></thead><tbody>${dockerVolumes.slice(0, 100).map((item) => `<tr><td>${esc(item.Name || '—')}</td><td>${esc(item.Driver || '—')}</td><td>${esc(item.Mountpoint || '—')}</td></tr>`).join('')}</tbody></table></div>` : '<p class="note">Nenhum volume Docker reportado.</p>'}
      <h3>Redes Docker</h3>
      ${dockerNetworks.length ? `<div class="infra-caps">${dockerNetworks.slice(0, 100).map((item) => `<span class="infra-cap">${esc(item.Name || item.Id || '—')}</span>`).join(' ')}</div>` : '<p class="note">Nenhuma rede Docker reportada.</p>'}
      <h3>Storage libvirt</h3>
      ${(libvirt.pools || []).length ? `<pre class="infra-pre">${esc((libvirt.pools || []).join('\n'))}</pre>` : '<p class="note">Nenhum pool libvirt reportado.</p>'}
      ${(libvirt.volumes || []).length ? `<pre class="infra-pre">${esc((libvirt.volumes || []).join('\n'))}</pre>` : ''}`;
  }

  function powerTab(data, node) {
    const wol = data.wol || {};
    const actions = (data.actions || []).map((action) => {
      if (!can('operator')) return '';
      const label = {
        status: 'Atualizar estado',
        on: 'Ligar',
        shutdown: 'Desligar (gracioso)',
        reboot: 'Reiniciar',
        off: 'Desligar à força',
        reset: 'Reset físico',
        wol: 'Enviar Wake-on-LAN',
      }[action] || action;
      return `<button type="button" class="btn ghost infra-mini" data-power-action="${esc(action)}">${esc(label)}</button>`;
    }).join(' ');
    return `
      <div class="infra-power-head">
        <div><span>Estado de energia</span><b>${powerBadge(data.power_status)}</b></div>
        <div><span>Estado do sistema operacional</span><b>${statusBadge(data.os_status)}</b></div>
        <div><span>Método</span><b>${esc(data.method || 'none')}</b></div>
      </div>
      <p class="note">${esc(data.detail || '')}</p>
      <p class="muted">O estado de energia é sempre exibido separado do estado de rede/OS. Um servidor pode estar ligado e sem Agent, ou desligado e ainda respondendo ao BMC.</p>
      ${wol.enabled ? `<p class="note">Wake-on-LAN: MAC <code>${esc(wol.mac || '—')}</code>, broadcast <code>${esc(wol.broadcast || '—')}</code>${wol.configured ? ' · senha SecureOn configurada' : ''}.</p>` : ''}
      <div class="infra-actions">${actions || '<span class="muted">Nenhuma ação de energia disponível para este servidor ou para o seu papel.</span>'}</div>
      <p class="note">Ações destrutivas exigem confirmação explícita. O envio de Wake-on-LAN não garante que o servidor ligue: depende de BIOS, NIC e configuração de rede.</p>`;
  }

  function connectionCard(title, enabled, configured, lines) {
    return `<div class="infra-conn-card${enabled ? ' enabled' : ''}">
      <div class="panel-head-row"><h3>${esc(title)}</h3><span class="infra-cap">${enabled ? 'Habilitado' : 'Desabilitado'}</span></div>
      ${lines.map((line) => `<p class="muted">${line}</p>`).join('')}
      ${configured === null ? '' : `<p class="muted">Credencial: ${configured ? 'configurada (cifrada)' : 'não configurada'}</p>`}
    </div>`;
  }

  function connectionsTab(data, node) {
    const c = data.connections || {};
    return `
      <div class="infra-conn-grid">
        ${connectionCard('Docker', c.docker?.enabled, null, [`Socket: <code>${esc(c.docker?.socket || '—')}</code>`])}
        ${connectionCard('Proxmox VE', c.proxmox?.enabled, c.proxmox?.configured, [`URL: <code>${esc(c.proxmox?.url || '—')}</code>`, `Token: <code>${esc(c.proxmox?.token_id || '—')}</code>`])}
        ${connectionCard('libvirt', c.libvirt?.enabled, null, [`URI: <code>${esc(c.libvirt?.uri || '—')}</code>`])}
        ${connectionCard('IPMI', c.ipmi?.enabled, c.ipmi?.configured, [`Host: <code>${esc(c.ipmi?.host || '—')}</code>`, `Usuário: ${esc(c.ipmi?.username || '—')}`, `Interface: ${esc(c.ipmi?.interface || 'padrão')}`])}
        ${connectionCard('Redfish', c.redfish?.enabled, c.redfish?.configured, [`URL: <code>${esc(c.redfish?.url || '—')}</code>`, `Usuário: ${esc(c.redfish?.username || '—')}`])}
        ${connectionCard('Wake-on-LAN', c.wol?.enabled, c.wol?.configured, [`MAC: <code>${esc(c.wol?.mac || '—')}</code>`, `Broadcast: <code>${esc(c.wol?.broadcast || '—')}</code>`])}
      </div>
      <p class="note">Segredos são cifrados no Master e nunca retornam pela API. O Agent e o Master não expõem sockets Docker, SSH, IPMI, VNC ou SPICE pela rede.</p>
      ${can('admin') ? `<div class="infra-actions"><button type="button" class="btn primary" data-edit-connections="${esc(node.id)}">Editar conexões</button></div>` : ''}`;
  }

  async function loadNodeTab(node, ntab, container) {
    if (!container || !document.contains(container)) return;
    try {
      if (ntab === 'overview') {
        container.innerHTML = overviewTab(node, node.kind === 'master');
        return;
      }
      if (ntab === 'connections') {
        const data = await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}/connections`);
        if (!document.contains(container)) return;
        container.innerHTML = connectionsTab(data, node);
        return;
      }
      if (ntab === 'power') {
        const data = await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}/power`);
        if (!document.contains(container)) return;
        container.innerHTML = powerTab(data, node);
        return;
      }
      const data = await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}/workloads`);
      if (!document.contains(container)) return;
      container.innerHTML = ntab === 'storage' ? storageTab(data) : workloadsTab(data);
    } catch (error) {
      if (document.contains(container)) {
        container.innerHTML = `<div class="note warn">${esc(error.message)}</div>`;
      }
    }
  }

  // ---------------------------------------------------------------------
  // Eventos
  // ---------------------------------------------------------------------

  async function renderEvents(container) {
    container.innerHTML = '<div class="skeleton"></div>';
    try {
      const data = await api('/api/v1/infrastructure/events?limit=200');
      if (!document.contains(container)) return;
      const events = data.events || [];
      container.innerHTML = `
        <div class="panel-head-row"><h2>Eventos</h2><span class="muted">${events.length} eventos · retenção de ${Number(data.retention_hours || 0)}h</span></div>
        <p class="note">Eventos operacionais do Data Center Mode. A auditoria administrativa completa fica disponível apenas para administradores na API <code>/audit</code>.</p>
        ${events.length ? `<div class="infra-events">${events.map((event) => `<div class="infra-event">
          <div>${severityBadge(event.severity)}</div>
          <div><div class="infra-event-head"><b>${esc(event.message || event.kind)}</b><small>${esc(fmtDate(event.at))}</small></div>
          <p class="muted">${esc(event.kind)}${event.node_id ? ` · Servidor <code>${esc(event.node_id)}</code>` : ''}</p></div>
        </div>`).join('')}</div>` : '<p class="note">Nenhum evento dentro da janela de retenção.</p>'}`;
    } catch (error) {
      if (document.contains(container)) container.innerHTML = `<div class="note warn">${esc(error.message)}</div>`;
    }
  }

  // ---------------------------------------------------------------------
  // Exportação
  // ---------------------------------------------------------------------

  async function renderExport(container) {
    container.innerHTML = '<div class="skeleton"></div>';
    try {
      const data = await api('/api/v1/infrastructure/export-jobs');
      if (!document.contains(container)) return;
      const jobs = data.jobs || [];
      container.innerHTML = `
        <div class="panel-head-row"><h2>Exportação</h2>${can('admin') ? '<button type="button" class="btn primary" id="infra-export-add">Nova regra</button>' : ''}</div>
        <p class="note">Baixe um snapshot agora ou configure regras agendadas. Destinos HTTPS recebem um POST com o conteúdo exportado; o token é cifrado e nunca retorna pela API.</p>
        <div class="infra-actions infra-downloads">
          <a class="btn ghost" href="/api/v1/infrastructure/export/download?format=json" download>Baixar JSON</a>
          <a class="btn ghost" href="/api/v1/infrastructure/export/download?format=csv" download>Baixar CSV</a>
          <a class="btn ghost" href="/api/v1/infrastructure/export/download?format=prometheus" download>Baixar Prometheus</a>
          <a class="btn ghost" href="/api/v1/infrastructure/metrics/prometheus" target="_blank" rel="noopener">Abrir endpoint Prometheus</a>
        </div>
        ${jobs.length ? `<div class="infra-table-wrap"><table class="infra-table"><thead><tr><th>Nome</th><th>Formato</th><th>Destino</th><th>Intervalo</th><th>Última execução</th><th>Estado</th><th>Ações</th></tr></thead><tbody>${jobs.map((job) => exportRow(job)).join('')}</tbody></table></div>` : '<p class="note">Nenhuma regra de exportação configurada.</p>'}`;
      const add = $('#infra-export-add', container);
      if (add) add.addEventListener('click', () => openExportForm(null));
      container.addEventListener('click', async (event) => {
        const run = event.target.closest('[data-export-run]');
        if (run) {
          run.disabled = true;
          try {
            const result = await api(`/api/v1/infrastructure/export-jobs/${encodeURIComponent(run.dataset.exportRun)}/run`, { method: 'POST', body: '{}' });
            CD().toast(result.delivered ? `Exportação entregue (${result.bytes} bytes).` : `Exportação executada (${result.bytes} bytes).`);
            await reload();
          } catch (error) {
            run.disabled = false;
            CD().toast(error.message, true);
          }
          return;
        }
        const edit = event.target.closest('[data-export-edit]');
        if (edit) {
          const job = jobs.find((item) => item.id === edit.dataset.exportEdit);
          if (job) openExportForm(job);
          return;
        }
        const remove = event.target.closest('[data-export-delete]');
        if (remove) {
          const job = jobs.find((item) => item.id === remove.dataset.exportDelete);
          if (!job) return;
          const confirmed = await confirmDialog({
            title: `Remover regra ${job.name}`,
            message: 'A regra será removida; os dados exportados anteriormente não são apagados.',
            confirmLabel: 'Remover regra',
            danger: true,
          });
          if (!confirmed) return;
          try {
            await api(`/api/v1/infrastructure/export-jobs/${encodeURIComponent(job.id)}`, { method: 'DELETE' });
            CD().toast('Regra removida.');
            await reload();
          } catch (error) {
            CD().toast(error.message, true);
          }
          return;
        }
        const toggle = event.target.closest('[data-export-toggle]');
        if (toggle) {
          const job = jobs.find((item) => item.id === toggle.dataset.exportToggle);
          if (!job) return;
          try {
            await api(`/api/v1/infrastructure/export-jobs/${encodeURIComponent(job.id)}`, {
              method: 'PATCH',
              body: JSON.stringify({ enabled: !job.enabled }),
            });
            await reload();
          } catch (error) {
            CD().toast(error.message, true);
          }
        }
      });
    } catch (error) {
      if (document.contains(container)) container.innerHTML = `<div class="note warn">${esc(error.message)}</div>`;
    }
  }

  function exportRow(job) {
    const last = job.last_result
      ? `${job.last_result.result === 'ok' ? 'OK' : 'Falha'} · ${CD().fmtBytes(job.last_result.bytes || 0)} · ${esc(fmtDate(job.last_run_at))}`
      : 'Nunca executada';
    const interval = Number(job.interval_secs || 0) === 0
      ? 'Manual'
      : `${Math.round(Number(job.interval_secs) / 60)} min`;
    return `<tr>
      <td><b>${esc(job.name)}</b><br><code>${esc(job.id)}</code></td>
      <td>${esc(job.format)}</td>
      <td>${job.destination === 'https' ? `<code>${esc(job.url || '—')}</code>${job.auth_configured ? '<br><span class="infra-cap">token</span>' : ''}` : 'Download'}</td>
      <td>${esc(interval)}</td>
      <td>${esc(last)}</td>
      <td>${job.enabled ? '<span class="infra-status ok"><i></i>Ativa</span>' : '<span class="infra-status unknown"><i></i>Inativa</span>'}</td>
      <td><div class="infra-row-actions">
        ${can('operator') ? `<button type="button" class="btn ghost infra-mini" data-export-run="${esc(job.id)}">Executar</button>` : ''}
        ${can('admin') ? `<button type="button" class="btn ghost infra-mini" data-export-edit="${esc(job.id)}">Editar</button>
        <button type="button" class="btn ghost infra-mini" data-export-toggle="${esc(job.id)}">${job.enabled ? 'Desativar' : 'Ativar'}</button>
        <button type="button" class="btn infra-danger infra-mini" data-export-delete="${esc(job.id)}">Remover</button>` : ''}
      </div></td>
    </tr>`;
  }

  function openExportForm(job) {
    const editing = Boolean(job);
    const nodes = cache.nodes || [];
    const body = CD().openModal({
      title: editing ? `Editar ${job.name}` : 'Nova regra de exportação',
      subtitle: 'O destino HTTPS é opcional; sem ele o conteúdo fica disponível para download.',
      html: `<form id="infra-export-form" class="infra-form">
        <label class="field">Nome<input type="text" name="name" maxlength="64" required value="${esc(job?.name || '')}" placeholder="Snapshot diário"></label>
        <label class="field">Formato<select name="format">
          <option value="json" ${job?.format === 'json' ? 'selected' : ''}>JSON completo</option>
          <option value="csv" ${job?.format === 'csv' ? 'selected' : ''}>CSV de métricas</option>
          <option value="prometheus" ${job?.format === 'prometheus' ? 'selected' : ''}>Prometheus exposition</option>
        </select></label>
        <label class="field">Destino<select name="destination">
          <option value="download" ${job?.destination === 'download' ? 'selected' : ''}>Download</option>
          <option value="https" ${job?.destination === 'https' ? 'selected' : ''}>POST HTTPS</option>
        </select></label>
        <label class="field">URL HTTPS<input type="url" name="url" maxlength="2048" value="${esc(job?.url || '')}" placeholder="https://destino.exemplo/receber" spellcheck="false"></label>
        <label class="field">Token Bearer${job?.auth_configured ? ' (configurado; deixe em branco para manter)' : ''}<input type="password" name="auth_token" autocomplete="new-password" placeholder="${job?.auth_configured ? '••••••••' : 'opcional'}"></label>
        <label class="toggle-row"><input type="checkbox" name="clear_auth"><span>Remover token configurado</span></label>
        <label class="field">Intervalo<select name="interval_secs">
          <option value="0" ${Number(job?.interval_secs || 0) === 0 ? 'selected' : ''}>Manual</option>
          <option value="300" ${Number(job?.interval_secs) === 300 ? 'selected' : ''}>5 minutos</option>
          <option value="900" ${Number(job?.interval_secs) === 900 ? 'selected' : ''}>15 minutos</option>
          <option value="3600" ${Number(job?.interval_secs) === 3600 ? 'selected' : ''}>1 hora</option>
          <option value="21600" ${Number(job?.interval_secs) === 21600 ? 'selected' : ''}>6 horas</option>
          <option value="86400" ${Number(job?.interval_secs) === 86400 ? 'selected' : ''}>24 horas</option>
        </select></label>
        <fieldset class="infra-fieldset"><legend>Servidores</legend>
          <p class="muted">Sem seleção, todos os servidores entram na exportação.</p>
          ${nodes.map((node) => `<label class="toggle-row"><input type="checkbox" name="nodes" value="${esc(node.id)}" ${job?.nodes?.includes(node.id) ? 'checked' : ''}><span>${esc(node.name)} <code>${esc(node.id)}</code></span></label>`).join('')}
        </fieldset>
        <label class="toggle-row"><input type="checkbox" name="enabled" ${job?.enabled === false ? '' : 'checked'}><span>Regra ativa</span></label>
        <p class="form-error" id="infra-export-error" role="alert"></p>
        <div class="infra-modal-actions"><button type="button" class="btn ghost" id="infra-export-cancel">Cancelar</button><button type="submit" class="btn primary">${editing ? 'Salvar regra' : 'Criar regra'}</button></div>
      </form>`,
    });
    $('#infra-export-cancel', body).addEventListener('click', () => CD().closeModal());
    $('#infra-export-form', body).addEventListener('submit', async (event) => {
      event.preventDefault();
      const form = event.currentTarget;
      const submit = $('button[type=submit]', form);
      const error = $('#infra-export-error', form);
      submit.disabled = true;
      error.textContent = '';
      const payload = {
        name: form.elements.name.value,
        format: form.elements.format.value,
        destination: form.elements.destination.value,
        url: form.elements.url.value,
        interval_secs: Number(form.elements.interval_secs.value || 0),
        enabled: form.elements.enabled.checked,
        nodes: $$('input[name=nodes]:checked', form).map((input) => input.value),
        clear_auth: form.elements.clear_auth.checked,
      };
      if (form.elements.auth_token.value) payload.auth_token = form.elements.auth_token.value;
      try {
        await api(editing ? `/api/v1/infrastructure/export-jobs/${encodeURIComponent(job.id)}` : '/api/v1/infrastructure/export-jobs', {
          method: editing ? 'PATCH' : 'POST',
          body: JSON.stringify(payload),
        });
        CD().closeModal();
        CD().toast(editing ? 'Regra atualizada.' : 'Regra de exportação criada.');
        await reload();
      } catch (exception) {
        error.textContent = exception.message;
        submit.disabled = false;
      }
    });
  }

  // ---------------------------------------------------------------------
  // Acesso (papéis)
  // ---------------------------------------------------------------------

  async function renderAccess(container) {
    container.innerHTML = '<div class="skeleton"></div>';
    let data;
    try {
      data = await api('/api/v1/infrastructure/access');
    } catch (error) {
      if (document.contains(container)) container.innerHTML = `<div class="note warn">${esc(error.message)}</div>`;
      return;
    }
    if (!document.contains(container)) return;
    const draft = { ...(data.roles || {}) };
    const draw = () => {
      const rows = Object.entries(draft).sort(([a], [b]) => a.localeCompare(b));
      container.innerHTML = `
        <div class="panel-head-row"><h2>Acesso</h2><span class="infra-cap">Seu papel: ${esc(data.current_role || currentRole)}</span></div>
        <p class="note">${data.mode === 'compat_admin'
          ? 'Nenhum papel explícito está configurado: todos os usuários autenticados são administradores, preservando o comportamento anterior.'
          : 'Quando há papéis explícitos, usuários não listados recebem somente leitura (viewer). Sempre mantenha ao menos um administrador.'}</p>
        <div class="infra-table-wrap"><table class="infra-table"><thead><tr><th>Usuário</th><th>Papel</th><th></th></tr></thead><tbody>
          ${rows.length ? rows.map(([user, role]) => `<tr>
            <td><code>${esc(user)}</code>${user === data.current_user ? ' <span class="infra-cap">você</span>' : ''}</td>
            <td><select data-role-user="${esc(user)}">
              ${(data.available || ['viewer', 'operator', 'admin']).map((value) => `<option value="${esc(value)}" ${value === role ? 'selected' : ''}>${esc(value)}</option>`).join('')}
            </select></td>
            <td><button type="button" class="btn infra-danger infra-mini" data-role-remove="${esc(user)}">Remover</button></td>
          </tr>`).join('') : '<tr><td colspan="3" class="muted">Nenhum papel explícito configurado.</td></tr>'}
        </tbody></table></div>
        <form id="infra-role-form" class="infra-form infra-inline-form">
          <label class="field">Usuário<input type="text" name="user" maxlength="128" required placeholder="nome.de.usuario"></label>
          <label class="field">Papel<select name="role">
            <option value="viewer">viewer</option><option value="operator">operator</option><option value="admin">admin</option>
          </select></label>
          <button type="submit" class="btn ghost">Adicionar</button>
        </form>
        <div class="infra-actions">
          <button type="button" class="btn primary" id="infra-role-save">Salvar papéis</button>
          <button type="button" class="btn ghost" id="infra-role-reload">Descartar alterações</button>
        </div>
        <p class="note">viewer: leitura. operator: leitura e ações em workloads/energia/exportação. admin: cadastro, conexões, credenciais e papéis. A autorização é aplicada no backend.</p>`;
      $$('select[data-role-user]', container).forEach((select) => {
        select.addEventListener('change', () => { draft[select.dataset.roleUser] = select.value; });
      });
      $$('[data-role-remove]', container).forEach((button) => {
        button.addEventListener('click', () => { delete draft[button.dataset.roleRemove]; draw(); });
      });
      $('#infra-role-form', container).addEventListener('submit', (event) => {
        event.preventDefault();
        const form = event.currentTarget;
        const user = form.elements.user.value.trim();
        if (!user) return;
        draft[user] = form.elements.role.value;
        draw();
      });
      $('#infra-role-save', container).addEventListener('click', async (event) => {
        const button = event.currentTarget;
        button.disabled = true;
        try {
          await api('/api/v1/infrastructure/access', { method: 'PATCH', body: JSON.stringify({ roles: draft }) });
          CD().toast('Papéis atualizados.');
          await reload();
        } catch (error) {
          button.disabled = false;
          CD().toast(error.message, true);
        }
      });
      $('#infra-role-reload', container).addEventListener('click', () => renderAccess(container));
    };
    draw();
  }

  // ---------------------------------------------------------------------
  // Formulários de servidor, provisionamento e conexões
  // ---------------------------------------------------------------------

  function openProvisionResult(result, wasExisting) {
    const node = result.node || {};
    const probe = result.probe || {};
    const p = node.provisioning || {};
    const importedCount = Number(p.imported_nodes || 0);
    const warnings = probe.warnings || [];
    const settings = probe.panel_settings;
    const body = CD().openModal({
      title: wasExisting ? 'Agent instalado' : 'Servidor adicionado',
      subtitle: 'O Agent foi instalado e conectado ao Master.',
      wide: true,
      html: `<div class="infra-provision-result">
        <p class="note ok-note"><b>${esc(node.name || probe.hostname || 'Servidor')}</b>${node.address ? ` (${esc(node.address)})` : ''} está cadastrado e com o Agent ativo.</p>
        <dl class="infra-details">
          <div><dt>Hostname remoto</dt><dd>${esc(probe.hostname || '—')}</dd></div>
          <div><dt>Sistema</dt><dd>${esc([probe.os, probe.arch].filter(Boolean).join(' · ') || '—')}</dd></div>
          <div><dt>Agent</dt><dd>Instalado e ativo</dd></div>
        </dl>
        ${probe.panel_found
          ? `<p class="note ok-note">Painel CobaltDeck encontrado${probe.panel_path ? ` em <code>${esc(probe.panel_path)}</code>` : ''}${probe.panel_service ? ` (serviço ${esc(probe.panel_service)})` : ''}. Os dados existentes foram preservados.</p>
             <p class="muted">${importedCount ? `${importedCount} servidor(es) importado(s) para esta lista.` : 'Nenhum servidor novo para importar (os existentes já estavam cadastrados ou eram este host).'}</p>
             ${settings ? `<p class="muted">Configurações lidas do painel existente: ${Object.entries(settings).map(([key, value]) => `<code>${esc(key)}</code>=${esc(value)}`).join(', ')}</p>` : ''}`
          : '<p class="muted">Nenhum painel CobaltDeck existente foi encontrado nesse servidor.</p>'}
        ${warnings.length ? `<div class="note warn">${warnings.map((warning) => `<div>${esc(warning)}</div>`).join('')}</div>` : ''}
        <div class="infra-modal-actions">
          <button type="button" class="btn ghost" data-close>Concluir</button>
          <button type="button" class="btn primary" id="infra-provision-open">Abrir servidor</button>
        </div>
      </div>`,
    });
    $('#infra-provision-open', body).addEventListener('click', () => {
      CD().closeModal();
      go({ node: node.id, tab: 'nodes' });
    });
  }

  function openProvisionForm(node) {
    const editing = Boolean(node);
    const body = CD().openModal({
      title: editing ? `Instalar Agent em ${node.name}` : 'Adicionar servidor',
      subtitle: editing
        ? 'Informe o acesso SSH. As credenciais são usadas somente nesta operação e não são salvas.'
        : 'Informe o acesso SSH do servidor. O CobaltDeck instala e configura o Agent automaticamente e, se já existir um painel nesse servidor, importa os dados sem sobrescrever nada.',
      wide: true,
      html: `<form id="infra-provision-form" class="infra-form">
        <div class="infra-form-grid">
          <label class="field">Nome (opcional)<input type="text" name="name" maxlength="64" value="${esc(node?.name || '')}" placeholder="Servidor do rack 02"></label>
          <label class="field">Hostname ou IP<input type="text" name="address" maxlength="255" required value="${esc(node?.address || '')}" placeholder="10.0.0.20" spellcheck="false" autocomplete="off"></label>
          <label class="field">Porta SSH<input type="number" name="ssh_port" min="1" max="65535" value="22" required></label>
          <label class="field">Usuário SSH<input type="text" name="ssh_user" maxlength="32" required value="root" placeholder="root" spellcheck="false" autocomplete="username"></label>
        </div>
        <label class="field">Autenticação<select name="auth_mode">
          <option value="password">Senha SSH</option>
          <option value="key">Chave privada SSH</option>
        </select></label>
        <label class="field" data-auth-password>Senha SSH<input type="password" name="password" autocomplete="current-password"></label>
        <div data-auth-key hidden>
          <label class="field">Chave privada SSH<textarea name="private_key" rows="5" spellcheck="false" placeholder="-----BEGIN OPENSSH PRIVATE KEY-----"></textarea></label>
          <label class="field">Senha da chave (opcional)<input type="password" name="key_passphrase" autocomplete="new-password"></label>
        </div>
        <label class="field">Senha sudo (opcional)<input type="password" name="sudo_password" autocomplete="new-password"><span class="muted">Deixe em branco se o usuário for root ou tiver sudo sem senha.</span></label>
        <details class="infra-advanced"><summary>Opções avançadas</summary>
          <label class="field">Plataforma<input type="text" name="platform" maxlength="32" value="${esc(node?.platform || 'linux')}" placeholder="linux" spellcheck="false"></label>
        </details>
        <p class="note">O CobaltDeck usa OpenSSH para instalar o Agent e conectar o servidor ao Master. A senha/chave não é salva. O Agent recebe um enrollment de uso único e guarda o token permanente cifrado no próprio servidor.</p>
        <p class="form-error" id="infra-provision-error" role="alert"></p>
        <p class="note infra-provision-progress" id="infra-provision-progress" hidden>Conectando por SSH, verificando o servidor e instalando o Agent… isso pode levar alguns minutos.</p>
        <div class="infra-modal-actions">
          ${editing ? '' : '<button type="button" class="btn ghost" id="infra-provision-manual">Cadastro manual</button>'}
          <button type="button" class="btn ghost" id="infra-provision-cancel">Cancelar</button>
          <button type="submit" class="btn primary">${editing ? 'Instalar Agent' : 'Adicionar e instalar Agent'}</button>
        </div>
      </form>`,
    });
    const form = $('#infra-provision-form', body);
    const auth = form.elements.auth_mode;
    const syncAuth = () => {
      const useKey = auth.value === 'key';
      $('[data-auth-password]', form).hidden = useKey;
      $('[data-auth-key]', form).hidden = !useKey;
      form.elements.password.required = !useKey;
      form.elements.private_key.required = useKey;
    };
    auth.addEventListener('change', syncAuth);
    syncAuth();
    $('#infra-provision-cancel', body).addEventListener('click', () => CD().closeModal());
    const manual = $('#infra-provision-manual', body);
    if (manual) manual.addEventListener('click', () => openNodeForm(null));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const submit = $('button[type=submit]', form);
      const error = $('#infra-provision-error', form);
      const progress = $('#infra-provision-progress', form);
      submit.disabled = true;
      error.textContent = '';
      progress.hidden = false;
      const value = (name) => (form.elements[name]?.value || '').trim();
      const payload = {
        address: value('address'),
        ssh_port: Number(value('ssh_port') || 22),
        ssh_user: value('ssh_user'),
        sudo_password: form.elements.sudo_password?.value || '',
        name: value('name'),
        platform: value('platform'),
      };
      if (editing) payload.node_id = node.id;
      if (auth.value === 'key') {
        payload.private_key = form.elements.private_key?.value || '';
        payload.key_passphrase = form.elements.key_passphrase?.value || '';
      } else {
        payload.password = form.elements.password?.value || '';
      }
      try {
        const result = await api('/api/v1/infrastructure/nodes/provision', {
          method: 'POST',
          body: JSON.stringify(payload),
        });
        CD().closeModal();
        await reload();
        openProvisionResult(result, editing);
      } catch (exception) {
        error.textContent = exception.message;
        progress.hidden = true;
        submit.disabled = false;
      }
    });
  }

  function openNodeForm(node) {
    const editing = Boolean(node);
    const body = CD().openModal({
      title: editing ? `Editar ${node.name}` : 'Cadastro manual de servidor',
      subtitle: editing
        ? 'Altera apenas os dados do cadastro; conexões e Agent são preservados.'
        : 'Cadastro manual sem instalar o Agent. Para configurar tudo automaticamente, use “Adicionar servidor”.',
      html: `<form id="infra-node-form" class="infra-form">
        <label class="field">Nome amigável<input type="text" name="name" maxlength="64" required value="${esc(node?.name || '')}" placeholder="Servidor do rack 02"></label>
        <label class="field">Hostname ou IP<input type="text" name="address" maxlength="255" required value="${esc(node?.address || '')}" placeholder="10.0.0.20" spellcheck="false"></label>
        <label class="field">Plataforma<input type="text" name="platform" maxlength="32" value="${esc(node?.platform || 'linux')}" placeholder="linux" spellcheck="false"></label>
        <label class="toggle-row"><input type="checkbox" name="enabled" ${node?.enabled === false ? '' : 'checked'}><span>Servidor habilitado para monitoramento</span></label>
        <p class="muted">Sem Agent, o estado fica “Desconhecido”. Nenhuma métrica ou capacidade será inventada.</p>
        <p class="form-error" id="infra-node-error" role="alert"></p>
        <div class="infra-modal-actions"><button type="button" class="btn ghost" id="infra-node-cancel">Cancelar</button><button type="submit" class="btn primary">${editing ? 'Salvar cadastro' : 'Cadastrar manualmente'}</button></div>
      </form>`,
    });
    $('#infra-node-cancel', body).addEventListener('click', () => CD().closeModal());
    $('#infra-node-form', body).addEventListener('submit', async (event) => {
      event.preventDefault();
      const form = event.currentTarget;
      const submit = $('button[type=submit]', form);
      const error = $('#infra-node-error', form);
      submit.disabled = true;
      error.textContent = '';
      const payload = {
        name: form.elements.name.value,
        address: form.elements.address.value,
        platform: form.elements.platform.value,
        enabled: form.elements.enabled.checked,
      };
      try {
        await api(editing ? `/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}` : '/api/v1/infrastructure/nodes', {
          method: editing ? 'PATCH' : 'POST',
          body: JSON.stringify(payload),
        });
        CD().closeModal();
        CD().toast(editing ? 'Servidor atualizado.' : 'Servidor cadastrado. Use “Instalar Agent automaticamente” para conectá-lo.');
        await reload();
      } catch (exception) {
        error.textContent = exception.message;
        submit.disabled = false;
      }
    });
  }

  function secretPlaceholder(configured) {
    return configured ? '•••••••• (deixe em branco para manter)' : '';
  }

  function openConnectionsForm(node) {
    const c = node.connections || {};
    const docker = c.docker || {};
    const proxmox = c.proxmox || {};
    const libvirt = c.libvirt || {};
    const ipmi = c.ipmi || {};
    const redfish = c.redfish || {};
    const wol = c.wol || {};
    const body = CD().openModal({
      title: `Conexões de ${node.name}`,
      subtitle: 'Segredos são cifrados no Master e nunca retornam pela API.',
      wide: true,
      html: `<form id="infra-conn-form" class="infra-form">
        <p class="note">Abra apenas os conectores que existem neste servidor. Todos são opcionais; segredos são cifrados no Master e nunca retornam pela API.</p>
        <details class="infra-fieldset infra-conn-details" ${docker.enabled ? 'open' : ''}><summary>Docker <span class="infra-cap">${docker.enabled ? 'Habilitado' : 'Desabilitado'}</span></summary>
          <div class="infra-conn-fields">
          <label class="toggle-row"><input type="checkbox" name="docker_enabled" ${docker.enabled ? 'checked' : ''}><span>Habilitar Docker Engine API</span></label>
          <label class="field">Socket Unix<input type="text" name="docker_socket" maxlength="512" value="${esc(docker.socket || '/var/run/docker.sock')}" spellcheck="false"></label>
          <p class="muted">O socket permanece local. Em servidor remoto, o Agent usa o socket configurado nele por <code>PANEL_AGENT_DOCKER_SOCKET</code>; este campo é informativo.</p>
          </div>
        </details>
        <details class="infra-fieldset infra-conn-details" ${proxmox.enabled ? 'open' : ''}><summary>Proxmox VE <span class="infra-cap">${proxmox.enabled ? 'Habilitado' : 'Desabilitado'}</span></summary>
          <div class="infra-conn-fields">
          <label class="toggle-row"><input type="checkbox" name="proxmox_enabled" ${proxmox.enabled ? 'checked' : ''}><span>Habilitar Proxmox VE</span></label>
          <label class="field">URL HTTPS<input type="url" name="proxmox_url" maxlength="2048" value="${esc(proxmox.url || '')}" placeholder="https://pve.exemplo:8006" spellcheck="false"></label>
          <label class="field">Token ID<input type="text" name="proxmox_token_id" maxlength="256" value="${esc(proxmox.token_id || '')}" placeholder="user@pve!token" spellcheck="false"></label>
          <label class="field">Token secret<input type="password" name="proxmox_token_secret" autocomplete="new-password" placeholder="${secretPlaceholder(proxmox.configured)}"></label>
          <label class="toggle-row"><input type="checkbox" name="proxmox_clear"><span>Remover token configurado</span></label>
          <label class="field">CA PEM (opcional)<textarea name="proxmox_ca_cert" rows="3" spellcheck="false" placeholder="-----BEGIN CERTIFICATE-----">${esc(proxmox.ca_cert || '')}</textarea></label>
          </div>
        </details>
        <details class="infra-fieldset infra-conn-details" ${libvirt.enabled ? 'open' : ''}><summary>libvirt <span class="infra-cap">${libvirt.enabled ? 'Habilitado' : 'Desabilitado'}</span></summary>
          <div class="infra-conn-fields">
          <label class="toggle-row"><input type="checkbox" name="libvirt_enabled" ${libvirt.enabled ? 'checked' : ''}><span>Habilitar libvirt local</span></label>
          <label class="field">URI<select name="libvirt_uri">
            ${['qemu:///system', 'qemu:///session', 'lxc:///', 'xen:///'].map((uri) => `<option value="${uri}" ${(libvirt.uri || 'qemu:///system') === uri ? 'selected' : ''}>${uri}</option>`).join('')}
          </select></label>
          <p class="muted">libvirt remoto não é executado nesta versão. Use Proxmox via API ou configure libvirt apenas no servidor local.</p>
          </div>
        </details>
        <details class="infra-fieldset infra-conn-details" ${ipmi.enabled ? 'open' : ''}><summary>IPMI <span class="infra-cap">${ipmi.enabled ? 'Habilitado' : 'Desabilitado'}</span></summary>
          <div class="infra-conn-fields">
          <label class="toggle-row"><input type="checkbox" name="ipmi_enabled" ${ipmi.enabled ? 'checked' : ''}><span>Habilitar IPMI (ipmitool)</span></label>
          <label class="field">Host<input type="text" name="ipmi_host" maxlength="255" value="${esc(ipmi.host || '')}" placeholder="10.0.0.10" spellcheck="false"></label>
          <label class="field">Usuário<input type="text" name="ipmi_username" maxlength="128" value="${esc(ipmi.username || '')}" autocomplete="off"></label>
          <label class="field">Senha<input type="password" name="ipmi_password" autocomplete="new-password" placeholder="${secretPlaceholder(ipmi.configured)}"></label>
          <label class="toggle-row"><input type="checkbox" name="ipmi_clear"><span>Remover senha configurada</span></label>
          <label class="field">Interface<select name="ipmi_interface">
            <option value="lanplus" ${(ipmi.interface || 'lanplus') === 'lanplus' ? 'selected' : ''}>lanplus</option>
            <option value="lan" ${ipmi.interface === 'lan' ? 'selected' : ''}>lan</option>
          </select></label>
          </div>
        </details>
        <details class="infra-fieldset infra-conn-details" ${redfish.enabled ? 'open' : ''}><summary>Redfish <span class="infra-cap">${redfish.enabled ? 'Habilitado' : 'Desabilitado'}</span></summary>
          <div class="infra-conn-fields">
          <label class="toggle-row"><input type="checkbox" name="redfish_enabled" ${redfish.enabled ? 'checked' : ''}><span>Habilitar Redfish</span></label>
          <label class="field">URL HTTPS<input type="url" name="redfish_url" maxlength="2048" value="${esc(redfish.url || '')}" placeholder="https://bmc.exemplo" spellcheck="false"></label>
          <label class="field">Usuário<input type="text" name="redfish_username" maxlength="128" value="${esc(redfish.username || '')}" autocomplete="off"></label>
          <label class="field">Senha<input type="password" name="redfish_password" autocomplete="new-password" placeholder="${secretPlaceholder(redfish.configured)}"></label>
          <label class="toggle-row"><input type="checkbox" name="redfish_clear"><span>Remover senha configurada</span></label>
          <label class="field">CA PEM (opcional)<textarea name="redfish_ca_cert" rows="3" spellcheck="false">${esc(redfish.ca_cert || '')}</textarea></label>
          </div>
        </details>
        <details class="infra-fieldset infra-conn-details" ${wol.enabled ? 'open' : ''}><summary>Wake-on-LAN <span class="infra-cap">${wol.enabled ? 'Habilitado' : 'Desabilitado'}</span></summary>
          <div class="infra-conn-fields">
          <label class="toggle-row"><input type="checkbox" name="wol_enabled" ${wol.enabled ? 'checked' : ''}><span>Habilitar Wake-on-LAN</span></label>
          <label class="field">MAC<input type="text" name="wol_mac" maxlength="32" value="${esc(wol.mac || '')}" placeholder="AA:BB:CC:DD:EE:FF" spellcheck="false"></label>
          <label class="field">Broadcast<input type="text" name="wol_broadcast" maxlength="32" value="${esc(wol.broadcast || '255.255.255.255')}" spellcheck="false"></label>
          <label class="toggle-row"><input type="checkbox" name="wol_secure_on" ${wol.secure_on === false ? '' : 'checked'}><span>Usar senha SecureOn</span></label>
          <label class="field">Senha SecureOn (4 ou 6 bytes)<input type="password" name="wol_secure_password" autocomplete="new-password" placeholder="${secretPlaceholder(wol.configured)}"></label>
          <label class="toggle-row"><input type="checkbox" name="wol_clear"><span>Remover senha SecureOn</span></label>
          </div>
        </details>
        <p class="form-error" id="infra-conn-error" role="alert"></p>
        <div class="infra-modal-actions"><button type="button" class="btn ghost" id="infra-conn-cancel">Cancelar</button><button type="submit" class="btn primary">Salvar conexões</button></div>
      </form>`,
    });
    $('#infra-conn-cancel', body).addEventListener('click', () => CD().closeModal());
    $('#infra-conn-form', body).addEventListener('submit', async (event) => {
      event.preventDefault();
      const form = event.currentTarget;
      const submit = $('button[type=submit]', form);
      const error = $('#infra-conn-error', form);
      submit.disabled = true;
      error.textContent = '';
      const value = (name) => form.elements[name]?.value ?? '';
      const checked = (name) => Boolean(form.elements[name]?.checked);
      const connections = {
        docker: { enabled: checked('docker_enabled'), socket: value('docker_socket') },
        proxmox: {
          enabled: checked('proxmox_enabled'),
          url: value('proxmox_url'),
          token_id: value('proxmox_token_id'),
          ca_cert: value('proxmox_ca_cert'),
          clear_secret: checked('proxmox_clear'),
        },
        libvirt: { enabled: checked('libvirt_enabled'), uri: value('libvirt_uri') },
        ipmi: {
          enabled: checked('ipmi_enabled'),
          host: value('ipmi_host'),
          username: value('ipmi_username'),
          interface: value('ipmi_interface'),
          clear_secret: checked('ipmi_clear'),
        },
        redfish: {
          enabled: checked('redfish_enabled'),
          url: value('redfish_url'),
          username: value('redfish_username'),
          ca_cert: value('redfish_ca_cert'),
          clear_secret: checked('redfish_clear'),
        },
        wol: {
          enabled: checked('wol_enabled'),
          mac: value('wol_mac'),
          broadcast: value('wol_broadcast'),
          secure_on: checked('wol_secure_on'),
          clear_secret: checked('wol_clear'),
        },
      };
      if (value('proxmox_token_secret')) connections.proxmox.token_secret = value('proxmox_token_secret');
      if (value('ipmi_password')) connections.ipmi.password = value('ipmi_password');
      if (value('redfish_password')) connections.redfish.password = value('redfish_password');
      if (value('wol_secure_password')) connections.wol.secure_password = value('wol_secure_password');
      try {
        await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}`, {
          method: 'PATCH',
          body: JSON.stringify({ connections }),
        });
        CD().closeModal();
        CD().toast('Conexões atualizadas.');
        await reload();
      } catch (exception) {
        error.textContent = exception.message;
        submit.disabled = false;
      }
    });
  }

  async function openEnrollment(node) {
    try {
      const [enrollment, master] = await Promise.all([
        api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}/enrollment`, {
          method: 'POST', body: '{}',
        }),
        api('/api/v1/infrastructure/agent/master'),
      ]);
      const item = enrollment.enrollment;
      const fingerprint = master.certificate_sha256;
      const command = `read -rsp 'Enrollment: ' PANEL_AGENT_ENROLL_TOKEN; echo\nexport PANEL_AGENT_ENROLL_TOKEN\nsudo --preserve-env=PANEL_AGENT_ENROLL_TOKEN bash deploy/install-agent.sh --master '${location.origin}' --node-id '${node.id}'${fingerprint ? ` --fingerprint '${fingerprint}'` : ''}\nunset PANEL_AGENT_ENROLL_TOKEN`;
      CD().openModal({
        title: `Enrollment manual de ${node.name}`,
        subtitle: 'Alternativa manual. O token é exibido uma única vez; não o envie por chat nem o grave em logs.',
        wide: true,
        html: `<div class="infra-enrollment">
          <p class="note warn">Enrollment de uso único, válido até ${esc(fmtDate(item.expires_at))}. Ao conectar, ele deixa de funcionar.</p>
          <label class="field">Token de enrollment<input type="text" readonly value="${esc(item.token)}" onclick="this.select()" spellcheck="false"></label>
          ${fingerprint ? `<label class="field">Fingerprint SHA-256 do Master<input type="text" readonly value="${esc(fingerprint)}" onclick="this.select()" spellcheck="false"></label>` : '<p class="note warn">O Master não expõe um certificado TLS direto. Valide o certificado do proxy HTTPS antes de instalar o Agent.</p>'}
          <p>Com o repositório no servidor que será monitorado, execute:</p>
          <pre class="infra-install-command">${esc(command)}</pre>
          <p class="muted">O instalador valida o certificado, cria um usuário de serviço sem privilégios, faz o primeiro push e ativa o systemd. O token permanente fica cifrado no servidor; no Master fica apenas o hash.</p>
          <div class="infra-modal-actions"><button type="button" class="btn primary" data-close>Concluir</button></div>
        </div>`,
      });
    } catch (error) {
      CD().toast(error.message, true);
    }
  }

  // ---------------------------------------------------------------------
  // Ações de workloads, energia e logs
  // ---------------------------------------------------------------------

  async function executeWorkloadAction(nodeId, target, action) {
    const destructive = ['stop', 'restart', 'shutdown', 'reboot', 'destroy'].includes(action);
    if (destructive) {
      const confirmed = await confirmDialog({
        title: `Confirmar ${action}`,
        message: `A ação "${action}" será enviada para ${target.workload_id} (${target.runtime}). Em servidor remoto, ela será executada pelo Agent no próximo contato.`,
        confirmLabel: `Executar ${action}`,
        danger: action === 'destroy' || action === 'stop',
      });
      if (!confirmed) return;
    }
    try {
      const payload = { ...target, action, confirm: destructive };
      const result = await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(nodeId)}/operations`, {
        method: 'POST',
        body: JSON.stringify(payload),
      });
      if (result.result?.queued) {
        CD().toast(`Operação enfileirada para o Agent (${result.result.operation_id}).`);
      } else {
        CD().toast(`Operação ${action} executada.`);
      }
      await reload();
    } catch (error) {
      CD().toast(error.message, true);
    }
  }

  async function executePowerAction(nodeId, action) {
    const destructive = ['shutdown', 'reboot', 'off', 'reset'].includes(action);
    if (destructive) {
      const confirmed = await confirmDialog({
        title: `Confirmar ${action}`,
        message: `A ação de energia "${action}" será enviada ao servidor. Isso pode desligar o servidor imediatamente.`,
        confirmLabel: `Executar ${action}`,
        danger: true,
      });
      if (!confirmed) return;
    }
    try {
      await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(nodeId)}/power`, {
        method: 'POST',
        body: JSON.stringify({ action, confirm: destructive }),
      });
      CD().toast(`Ação de energia ${action} executada.`);
      await reload();
    } catch (error) {
      CD().toast(error.message, true);
    }
  }

  async function openLogs(target) {
    try {
      const data = await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(target.node)}/workloads/${encodeURIComponent(target.runtime)}/${encodeURIComponent(target.workload_id)}/logs?tail=300`);
      if (!data.available) {
        CD().openModal({
          title: 'Logs indisponíveis',
          html: `<p class="note warn">${esc(data.detail || 'Este workload não expõe logs nesta versão.')}</p><div class="infra-modal-actions"><button type="button" class="btn primary" data-close>Fechar</button></div>`,
        });
        return;
      }
      CD().openModal({
        title: `Logs de ${target.workload_id}`,
        subtitle: `Últimas ${data.tail} linhas`,
        wide: true,
        html: `<pre class="infra-pre infra-log">${esc(data.logs || '')}</pre><div class="infra-modal-actions"><button type="button" class="btn primary" data-close>Fechar</button></div>`,
      });
    } catch (error) {
      CD().toast(error.message, true);
    }
  }

  async function openConsole(target) {
    try {
      const data = await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(target.node)}/workloads/${encodeURIComponent(target.runtime)}/${encodeURIComponent(target.workload_id)}/console`);
      CD().openModal({
        title: `Console de ${target.workload_id}`,
        html: `<p class="note warn">${esc(data.reason || 'Console indisponível.')}</p>
          <p class="muted">Nenhuma porta VNC/SPICE é aberta pelo CobaltDeck. Um proxy autenticado com token temporário é pré-requisito para uma versão futura.</p>
          <div class="infra-modal-actions"><button type="button" class="btn primary" data-close>Fechar</button></div>`,
      });
    } catch (error) {
      CD().toast(error.message, true);
    }
  }

  // ---------------------------------------------------------------------
  // Render principal
  // ---------------------------------------------------------------------

  function renderNodesTab(container, params) {
    const overview = cache.overview || {};
    const nodes = cache.nodes;
    const counts = overview.nodes || {};
    const local = overview.local || {};
    const cpu = local.cpu_pct == null ? '—' : `${CD().nf1.format(local.cpu_pct)}%`;
    const ram = local.ram_used == null ? '—' : `${CD().fmtBytes(local.ram_used)} de ${CD().fmtBytes(local.ram_total)}`;
    container.innerHTML = `
      <section class="infra-stats" aria-label="Resumo dos servidores">
        <div class="infra-stat"><span>Servidores cadastrados</span><b>${Number(counts.total || 0)}</b><small>${Number(counts.online || 0)} online · ${Number(counts.offline || 0)} offline</small></div>
        <div class="infra-stat"><span>Precisam de atenção</span><b>${Number(counts.unknown || 0) + Number(counts.degraded || 0)}</b><small>${Number(counts.unknown || 0)} desconhecidos · ${Number(counts.degraded || 0)} com dados antigos</small></div>
        <div class="infra-stat"><span>CPU deste servidor</span><b>${cpu}</b><small>Valor do Master, não uma soma entre servidores</small></div>
        <div class="infra-stat"><span>RAM deste servidor</span><b class="infra-stat-small">${ram}</b><small>${local.ram_pct == null ? 'Sem amostra' : `${CD().nf1.format(local.ram_pct)}% utilizada`}</small></div>
      </section>
      <p class="note infra-aggregation">${esc(overview.aggregate?.method || 'Percentuais não são somados entre hosts.')}</p>
      <section class="panel infra-panel">
        <div class="panel-head-row"><h2>Servidores</h2><span class="muted">${nodes.length} no total</span></div>
        <div class="infra-table-wrap"><table class="infra-table"><thead><tr><th>Servidor / ID</th><th>Endereço</th><th>Plataforma</th><th>Estado</th><th>Recursos</th><th>Último contato</th><th></th></tr></thead><tbody>${nodes.map(nodeRow).join('')}</tbody></table></div>
      </section>
      <section class="panel infra-panel" id="infra-detail" hidden></section>`;

    container.addEventListener('click', async (event) => {
      const open = event.target.closest('[data-open-node]');
      if (open) {
        go({ node: open.dataset.openNode, tab: 'nodes' });
        return;
      }
      const close = event.target.closest('[data-close-detail]');
      if (close) {
        go({ tab: 'nodes' });
        return;
      }
      const nodeTab = event.target.closest('[data-node-tab]');
      if (nodeTab) {
        go({ node: currentNodeId, ntab: nodeTab.dataset.nodeTab, tab: 'nodes' });
        return;
      }
      const provision = event.target.closest('[data-provision-node]');
      if (provision) {
        const node = cache.nodes.find((item) => item.id === provision.dataset.provisionNode);
        if (node && node.kind !== 'master') openProvisionForm(node);
        return;
      }
      const enroll = event.target.closest('[data-enroll-node]');
      if (enroll) {
        const node = cache.nodes.find((item) => item.id === enroll.dataset.enrollNode);
        if (node && node.kind !== 'master') await openEnrollment(node);
        return;
      }
      const editConn = event.target.closest('[data-edit-connections]');
      if (editConn) {
        const node = cache.nodes.find((item) => item.id === editConn.dataset.editConnections);
        if (node) openConnectionsForm(node);
        return;
      }
      const test = event.target.closest('[data-test-node]');
      if (test) {
        const node = cache.nodes.find((item) => item.id === test.dataset.testNode);
        if (!node) return;
        test.disabled = true;
        try {
          const result = await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}/test-connection`, {
            method: 'POST', body: '{}',
          });
          CD().toast(result.detail, !result.reachable);
          await reload();
        } catch (error) {
          test.disabled = false;
          CD().toast(error.message, true);
        }
        return;
      }
      const edit = event.target.closest('[data-edit-node]');
      if (edit) {
        const node = cache.nodes.find((item) => item.id === edit.dataset.editNode);
        if (node && node.kind !== 'master') openNodeForm(node);
        return;
      }
      const toggleNode = event.target.closest('[data-toggle-node]');
      if (toggleNode) {
        const node = cache.nodes.find((item) => item.id === toggleNode.dataset.toggleNode);
        if (!node || node.kind === 'master') return;
        toggleNode.disabled = true;
        try {
          await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}`, {
            method: 'PATCH',
            body: JSON.stringify({ enabled: !node.enabled }),
          });
          CD().toast(node.enabled ? 'Servidor desabilitado; o cadastro foi preservado.' : 'Servidor habilitado.');
          await reload();
        } catch (error) {
          toggleNode.disabled = false;
          CD().toast(error.message, true);
        }
        return;
      }
      const remove = event.target.closest('[data-delete-node]');
      if (remove) {
        const node = cache.nodes.find((item) => item.id === remove.dataset.deleteNode);
        if (!node || node.kind === 'master') return;
        const confirmed = await confirmDialog({
          title: `Remover ${node.name}`,
          message: 'Remove apenas o cadastro e revoga enrollments deste servidor. Eventos e histórico de auditoria são preservados. Esta ação não desliga o servidor.',
          confirmLabel: 'Remover servidor',
          danger: true,
        });
        if (!confirmed) return;
        try {
          await api(`/api/v1/infrastructure/nodes/${encodeURIComponent(node.id)}`, { method: 'DELETE' });
          CD().toast('Servidor removido; o histórico foi preservado.');
          go({ tab: 'nodes' });
        } catch (error) {
          CD().toast(error.message, true);
        }
        return;
      }
      const workload = event.target.closest('[data-workload-action]');
      if (workload) {
        const target = JSON.parse(workload.dataset.workload || '{}');
        await executeWorkloadAction(currentNodeId, target, workload.dataset.workloadAction);
        return;
      }
      const power = event.target.closest('[data-power-action]');
      if (power) {
        await executePowerAction(currentNodeId, power.dataset.powerAction);
        return;
      }
      const logs = event.target.closest('[data-logs]');
      if (logs) {
        await openLogs(JSON.parse(logs.dataset.logs || '{}'));
        return;
      }
      const consoleButton = event.target.closest('[data-console]');
      if (consoleButton) {
        await openConsole(JSON.parse(consoleButton.dataset.console || '{}'));
      }
    });

    const selectedId = params.get('node');
    currentNodeId = selectedId || null;
    if (selectedId) {
      const detail = $('#infra-detail', container);
      const selected = nodes.find((node) => node.id === selectedId);
      const withMetrics = selected?.kind === 'master'
        ? {
            ...selected,
            metrics_summary: {
              received_at: local.updated_at, cpu_pct: local.cpu_pct,
              ram_used: local.ram_used, ram_total: local.ram_total,
              net_up_bps: null, net_down_bps: null, disks: 0,
            },
          }
        : selected;
      detail.hidden = false;
      if (!selected) {
        detail.innerHTML = `<div class="panel-head-row"><h2>Servidor não encontrado</h2></div><p class="note warn">O cadastro pode ter sido removido.</p><button type="button" class="btn ghost" data-close-detail>Voltar à lista</button>`;
      } else {
        detail.innerHTML = nodeHeader(withMetrics);
        const tab = params.get('ntab') || 'overview';
        loadNodeTab(withMetrics, tab, $('#infra-node-tab', detail));
        detail.scrollIntoView({ block: 'nearest' });
      }
    }
  }

  async function render(root, params = new URLSearchParams()) {
    activeRoot = root;
    activeParams = new URLSearchParams(params);
    root.innerHTML = '<div class="skeleton"></div>';
    let config;
    try {
      config = await api('/api/v1/infrastructure/config');
    } catch (error) {
      if (!document.contains(root)) return;
      root.innerHTML = `<section class="panel"><h2>Servidores indisponível</h2><p class="note warn">${esc(error.message)}</p><p class="muted">Esta seção requer o backend Rust com o gerenciamento de servidores. O modo single-server não foi alterado.</p></section>`;
      return;
    }
    if (!document.contains(root)) return;
    const enabled = Boolean(config.config?.enabled);
    currentRole = config.access?.role || 'admin';
    CD().setInfrastructure(enabled);
    if (!enabled) {
      renderDisabled(root);
      return;
    }

    let overview;
    let nodesData;
    try {
      [overview, nodesData] = await Promise.all([
        api('/api/v1/infrastructure/overview'),
        api('/api/v1/infrastructure/nodes'),
      ]);
    } catch (error) {
      if (!document.contains(root)) return;
      root.innerHTML = `<div class="note warn">${esc(error.message)}</div>`;
      return;
    }
    if (!document.contains(root)) return;
    cache = { nodes: nodesData.nodes || [], overview };
    const tab = activeParams.get('tab') || 'nodes';
    root.innerHTML = `
      <div class="infra-page">
        <div class="infra-toolbar">
          <div>
            <h2 class="infra-title">Servidores</h2>
            <p class="muted">Visão centralizada dos servidores. O servidor local (Master) é monitorado sem Agent.</p>
          </div>
          <div class="infra-actions">
            <span class="infra-cap" title="Papel efetivo do usuário">${esc(config.access?.user || '')} · ${esc(currentRole)}</span>
            <button type="button" class="btn ghost" id="infra-refresh">Atualizar</button>
            ${can('admin') ? '<button type="button" class="btn primary" id="infra-add">Adicionar servidor</button>' : ''}
          </div>
        </div>
        <nav class="infra-tabs" aria-label="Seções de infraestrutura">
          ${tabButton('Servidores', 'nodes', tab)}
          ${tabButton('Eventos', 'events', tab)}
          ${tabButton('Exportação', 'export', tab)}
          ${can('admin') ? tabButton('Acesso', 'access', tab) : ''}
        </nav>
        <div id="infra-main"></div>
      </div>`;
    const main = $('#infra-main', root);
    $('#infra-refresh', root).addEventListener('click', () => reload());
    const add = $('#infra-add', root);
    if (add) add.addEventListener('click', () => openProvisionForm(null));
    $$('[data-main-tab]', root).forEach((button) => {
      button.addEventListener('click', () => go({ tab: button.dataset.mainTab }));
    });
    if (tab === 'events') {
      await renderEvents(main);
    } else if (tab === 'export') {
      await renderExport(main);
    } else if (tab === 'access') {
      if (can('admin')) await renderAccess(main);
      else go({ tab: 'nodes' });
    } else {
      renderNodesTab(main, activeParams);
    }
  }

  async function mountSettings(root) {
    const section = $('#s-infra-section', root);
    if (!section) return;
    let config;
    try {
      config = await api('/api/v1/infrastructure/config');
    } catch {
      // Backend Python ou versão antiga: a opção simplesmente não existe.
      section.hidden = true;
      return;
    }
    if (!document.contains(section)) return;
    const enabled = Boolean(config.config?.enabled);
    const canManage = (ROLE_RANK[config.access?.role] || 1) >= ROLE_RANK.admin;
    section.hidden = false;
    section.innerHTML = `
      <div class="panel-head-row"><h2>Gerenciamento de servidores</h2><span class="infra-optional">Opcional · Data Center Mode</span></div>
      <p class="muted">Adicione outros servidores informando o acesso SSH; o CobaltDeck instala o Agent automaticamente e importa os dados de um painel que já exista neles.</p>
      <label class="toggle-row"><input type="checkbox" id="s-infra-enabled" ${canManage ? '' : 'disabled'}><span>Ativar gerenciamento de servidores</span></label>
      ${canManage ? '' : '<p class="muted">Somente administradores podem alterar o modo. A seção de servidores continua disponível conforme o seu papel.</p>'}
      <p class="muted">Ao desativar, a seção de servidores é ocultada. Servidores, configurações, credenciais e históricos são preservados; nenhum servidor remoto é desligado ou alterado.</p>
      <div><a class="btn ghost" href="#/infrastructure" id="s-infra-open" ${enabled ? '' : 'hidden'}>Abrir servidores</a></div>`;
    const toggle = $('#s-infra-enabled', section);
    const open = $('#s-infra-open', section);
    toggle.checked = enabled;
    if (canManage) toggle.addEventListener('change', async () => {
      const wanted = toggle.checked;
      if (!wanted) {
        const confirmed = await confirmDialog({
          title: 'Desativar gerenciamento de servidores',
          message: 'A interface multi-servidor será ocultada, mas todos os servidores, configurações e históricos serão preservados. O monitoramento local continua normalmente.',
          confirmLabel: 'Desativar e preservar dados',
        });
        if (!confirmed) {
          toggle.checked = true;
          return;
        }
      }
      toggle.disabled = true;
      try {
        const response = await api('/api/v1/infrastructure/config', {
          method: 'PATCH',
          body: JSON.stringify({ enabled: wanted }),
        });
        const nowEnabled = Boolean(response.config?.enabled);
        CD().setInfrastructure(nowEnabled);
        open.hidden = !nowEnabled;
        CD().toast(nowEnabled ? 'Gerenciamento de servidores ativado.' : 'Gerenciamento de servidores desativado; servidores e históricos preservados.');
      } catch (error) {
        toggle.checked = !wanted;
        CD().toast(error.message, true);
      } finally {
        toggle.disabled = false;
      }
    });
  }

  window.CDInfra = { render, mountSettings };
})();
