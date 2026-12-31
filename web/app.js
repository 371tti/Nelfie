// Keep the loading screen visible while the dashboard styles and session load.
const stylesReady = Promise.all([...document.querySelectorAll('link[as="style"]')].map(link =>
  new Promise((resolve, reject) => {
    link.onload = resolve
    link.onerror = () => reject(Error('スタイルを読み込めませんでした。'))
    link.rel = 'stylesheet'
  })
))

const $ = selector => document.querySelector(selector)
const registryPage = location.pathname === '/registry'
const pluginId = location.pathname.split('/')[4]
const dialog = $('#dialog')
const content = $('#content')
const search = $('#search')
const filter = $('#filter')
const apiFilter = $('#api-filter')
const selectedVersions = new Map()
const upload = $('#upload')
const welcome = $('#welcome')
const session = $('#session')
const workspace = $('#workspace')
const moderation = registryPage && new URLSearchParams(location.search).has('moderate')
let me
let writable
let guild
let revision
let installed
let maxPermissionLevel
let packages
const base = () => '/api/guilds/' + guild.id
function destination(id) {
  if (!registryPage) return '/guilds/' + id
  const params = new URLSearchParams(location.search)
  params.set('guild', id)
  return '/registry?' + params
}

function el(tag, className, ...items) {
  const node = document.createElement(tag)
  node.className = className
  node.append(...items)
  return node
}

function button(label, action, style = 'secondary') {
  const node = el('button', 'ui-button-' + style, label)
  node.type = 'button'
  node.addEventListener('click', action)
  return node
}

async function api(path, data, headers = {}) {
  if (data !== undefined && path.startsWith('/api/guilds/')) headers['If-Match'] = '"' + revision + '"'
  const zip = data instanceof File
  const response = await fetch(path, data === undefined ? {} : {
    method: 'POST',
    headers: {...headers, 'X-Nelfie': '1', 'Content-Type': zip ? 'application/zip' : 'application/json'},
    body: zip ? data : JSON.stringify(data)
  })
  if (response.status === 401) {
    dialog.close()
    me = null
    workspace.hidden = true
    welcome.hidden = false
    const error = await response.json()
    $('#login').hidden = Boolean(error.local_login)
    const message = error.local_login ? error.error : '管理する Guild を選択するには、Discord でログインしてください。'
    session.textContent = message
    throw Error(message)
  }
  const attachment = response.headers.get('content-disposition')?.match(/^attachment; filename(?:\*=UTF-8''([a-zA-Z0-9%._-]+)|=([a-zA-Z0-9._-]+))$/)
  if (response.ok && attachment) {
    const blob = await response.blob()
    return new File([blob], attachment[1] ? decodeURIComponent(attachment[1]) : attachment[2], {type: blob.type})
  }
  const body = await response.text()
  if (!response.ok) {
    const failure = response.headers.get('content-type')?.includes('application/json')
      ? JSON.parse(body) : {error: body}
    const error = Error(failure.error || 'リクエストに失敗しました（' + response.status + '）')
    if (failure.retry_at) error.message += ' 次に送信できるのは ' + new Date(failure.retry_at * 1000).toLocaleString('ja-JP') + ' です。'
    if (response.status === 429) error.retryAfter = Number(response.headers.get('Retry-After'))
    error.field = failure.field
    throw error
  }
  return body && JSON.parse(body)
}

function toast(node, message, state) {
  clearTimeout(node.timer)
  node.hidden = !message
  node.replaceChildren()
  if (!message) return
  node.className = 'ui-toast ui-state--' + state
  const close = button('閉じる', () => toast(node, ''), 'quiet')
  node.append(el('div', 'layout-cluster x-between gap-half', el('span', '', message), close))
  const pause = () => clearTimeout(node.timer)
  const resume = () => {
    pause()
    if (state === 'success' && !node.matches(':hover,:focus-within')) {
      node.timer = setTimeout(() => toast(node, ''), 5000)
    }
  }
  node.onmouseenter = close.onfocus = pause
  node.onmouseleave = close.onblur = resume
  resume()
}

function feedback(node, message, error = false) {
  if (node.parentElement === $('#notifications')) return toast(node, message, error ? 'warning' : 'success')
  node.className = message ? 'ui-alert ui-state--' + (error ? 'warning' : 'success') : ''
  node.textContent = message
}

// Keep each failure beside the action that can be retried.
function action(label, submit, style = 'primary') {
  const send = el('button', 'ui-button-' + style, label)
  send.type = 'submit'
  const output = el('output', '')
  let downloadUrl
  const form = el('form', 'layout-stack', el('div', 'form-actions', send), output)
  form.addEventListener('submit', async event => {
    event.preventDefault()
    const busy = dialog.open ? dialog : $('#management')
    busy.inert = true
    feedback($('#status'), '')
    send.textContent = '処理中…'
    if (downloadUrl) URL.revokeObjectURL(downloadUrl)
    feedback(output, '')
    try {
      const result = await submit()
      if (result instanceof Blob) {
        downloadUrl = URL.createObjectURL(result)
        const link = el('a', 'ui-button-secondary', result.name + ' をダウンロード')
        link.href = downloadUrl
        link.download = result.name
        if (result.type === 'image/png' || result.type === 'audio/wav') {
          const preview = el(result.type === 'image/png' ? 'img' : 'audio', 'command-preview')
          if (preview instanceof HTMLAudioElement) preview.controls = true
          else preview.alt = result.name
          preview.src = downloadUrl
          output.append(preview)
        }
        output.append(link)
      } else if (result) feedback(output, result)
    } catch (error) {
      const field = error.field && form.elements.namedItem('field-' + error.field)
      if (field) {
        busy.inert = false
        field.setCustomValidity(error.message)
        field.reportValidity()
      } else {
        feedback(output, error.message, true)
        output.scrollIntoView({block: 'nearest'})
      }
    } finally {
      busy.inert = false
      send.textContent = label
    }
  })
  return form
}

dialog.addEventListener('cancel', event => {
  if (dialog.inert) event.preventDefault()
})
$('#close').onclick = () => dialog.close()
dialog.onclose = () => {
  for (const link of content.querySelectorAll('a[download]')) URL.revokeObjectURL(link.href)
  content.replaceChildren()
}

function showDialog(title, ...items) {
  $('#title').textContent = title
  content.replaceChildren(...items)
  if (!dialog.open) dialog.showModal()
  else $('#title').focus()
  content.scrollTop = 0
}

async function change(path, data, message, headers) {
  await api(base() + path, data, headers)
  if (dialog.open) dialog.close()
  if (path.endsWith('/remove')) {
    location.replace($('#guild-link').href)
    return
  }
  await loadGuild()
  feedback($('#status'), message)
}

let formId = 0

function editor(fields, save, groups, commandName) {
  const command = !groups
  const readers = []
  const form = action(command ? '実行' : '設定を保存', () => {
    const values = Object.create(null)
    for (const read of readers) read(values)
    return save(values)
  })
  const rows = el('div', 'layout-stack gap-0')
  if (!command) {
    form.id = 'settings'
    const bar = form.firstElementChild
    const undo = button('変更を戻す', () => manage(installed.find(p => p.id === pluginId)), 'quiet')
    undo.hidden = true
    bar.firstElementChild.before(undo)
    bar.className = 'save-bar layout-cluster x-between'
    bar.prepend(el('small', '', '保存すると、このプラグインに設定が反映されます。'))
    form.oninput = () => {
      feedback($('#status'), '')
      bar.classList.add('dirty')
      undo.hidden = false
      $('#page-actions .ui-switch-input').disabled = true
      bar.querySelector('small').textContent = '未保存の変更があります。'
    }
  }
  form.prepend(rows)
  const sections = new Map()
  for (const field of fields) {
    const key = command ? field.name : field.key
    const parts = key.split('.')
    const leaf = parts.pop()
    let parent = rows
    let path = ''
    for (const part of parts) {
      path = path ? path + '.' + part : part
      if (!sections.has(path)) {
        const title = /^\d+$/.test(part) ? '項目 ' + (Number(part) + 1)
          : Object.hasOwn(groups, path) ? groups[path] : part
        const section = el('fieldset', 'layout-stack gap-0', el('legend', '', title))
        parent.append(section)
        sections.set(path, section)
      }
      parent = sections.get(path)
    }
    const options = field.choices?.length ? field.choices : command && field.kind === 'boolean' && !field.required
      ? [['オン', 'true'], ['オフ', 'false']] : null
    const multiline = command && field.kind === 'string' && !options && !field.autocomplete
    const input = document.createElement(options ? 'select' : multiline ? 'textarea' : 'input')
    input.name = 'field-' + key
    const label = el('label', '')
    const controls = el('div', 'layout-stack gap-half', label)
    const description = el('div', 'field-caption', field.description || leaf)
    const limits = []
    if (field.min != null) limits.push(field.min + ' 以上')
    if (field.max != null) limits.push(field.max + ' 以下')
    if (field.kind === 'integer') limits.push('整数')
    if (limits.length) description.append(el('small', '', limits.join(' ・ ')))
    if (field.pattern) description.append(el('small', '', '入力形式 ', el('code', '', field.pattern)))
    description.id = 'help-' + formId++
    const warning = el('small', 'field-error')
    warning.id = 'error-' + description.id
    input.setAttribute('aria-describedby', description.id + ' ' + warning.id)
    input.oninvalid = () => {
      input.setAttribute('aria-invalid', 'true')
      warning.textContent = input.validationMessage
    }
    input.oninput = () => {
      input.setCustomValidity('')
      input.removeAttribute('aria-invalid')
      warning.textContent = ''
    }
    parent.append(el('div', 'layout-form-row', description, controls))
    const labelName = /^\d+$/.test(leaf) ? '項目 ' + (Number(leaf) + 1) : leaf
    const name = labelName + (field.required ? '（必須）' : '')
    if (options) {
      input.required = field.required
      input.add(new Option(field.required ? '選択してください' : '既定値を使う', ''))
      for (const [title, value] of options) input.add(new Option(title, value))
      label.className = 'ui-field'
      label.append(el('span', '', name), input)
      controls.append(warning)
      readers.push(values => { if (input.value) values[key] = input.value })
      continue
    }
    if (field.kind === 'boolean') {
      switchControl(label, input, field.value === 'true', name)
      readers.push(values => values[key] = String(input.checked))
      continue
    }
    const secret = field.kind === 'secret'
    if (multiline) {
      input.rows = 3
      input.maxLength = 6000
    } else input.type = secret ? 'password' : ['number', 'integer'].includes(field.kind) ? 'number' : 'text'
    if (field.kind === 'number') input.step = 'any'
    if (field.min_length != null) input.minLength = field.min_length
    if (field.max_length != null) input.maxLength = field.max_length
    if (field.autocomplete) {
      const list = el('datalist', '')
      list.id = 'choices-' + description.id
      controls.append(list)
      input.setAttribute('list', list.id)
      input.autocomplete = 'off'
      let timer, version = 0
      const suggest = () => {
        clearTimeout(timer)
        const id = ++version
        list.replaceChildren()
        timer = setTimeout(async () => {
          if (document.activeElement !== input) return
          const args = Object.create(null)
          for (const read of readers) read(args)
          args[key] = input.value
          try {
            const results = await api(base() + '/complete', {command: commandName, arguments: args, focused: key})
            if (version === id) list.replaceChildren(...results.map(([name, value]) => new Option(name, value)))
          } catch (error) {
            if (version === id) warning.textContent = error.message
          }
        }, 160)
      }
      input.addEventListener('focus', suggest)
      input.addEventListener('input', suggest)
    }
    for (const attr of ['min', 'max']) {
      if (field[attr] != null) input[attr] = field[attr]
    }
    if (secret) input.autocomplete = 'new-password'
    else input.value = field.value ?? ''
    input.placeholder = ' '
    input.required = field.required && !(secret && field.configured)
    label.className = 'ui-field'
    label.append(el('span', '', name), input)
    controls.append(warning)
    let remove
    if (secret) {
      controls.append(el('small', '', field.configured ? '設定済み。空欄で現在の値を維持します。' : '未設定。保存後に値を表示することはできません。'))
      if (field.configured && !field.required) {
        remove = document.createElement('input')
        remove.type = 'checkbox'
        remove.onchange = () => {
          input.disabled = remove.checked
          input.oninput()
        }
        controls.append(el('label', '', remove, ' 保存時に削除'))
      }
    }
    readers.push(values => {
      if (remove?.checked) values[key] = ''
      else if (input.value || (!secret && !command)) values[key] = input.value
    })
  }
  return form
}

function sourceLabel({source}) {
  return source ? '公開者　' + source.publisher + '　配布元　' + source.registry : 'ローカルパッケージ'
}

const operations = new Map([
  ['api.optional', {label: 'API 連携', title: '任意 API の利用', description: '管理者が選んだ任意 API の一覧を取得し、1 回の実行で最大 8 回呼び出す'}],
  ['discord.typing', {title: '入力中の表示', description: 'メンションへの返信を準備している間、元のチャンネルに入力中と表示する'}],
  ['discord.voice', {label: 'VC 接続', title: 'ボイスチャンネルへの参加', description: '実行者がいる VC に参加し、音声を再生・停止する'}],
  ['discord.voice.announcements', {label: 'VC 通知', title: '入退室とシステム通知の読み上げ', description: '接続中の VC で参加・退出した人の表示名と、読み上げ対象チャンネルの通知をプラグインが受け取り、音声合成先に送信する'}],
  ['discord.messages.read', {title: '投稿の読み取り', description: 'VC 接続中に呼び出し元チャンネルの投稿本文と Bot の公開返信を受け取る'}],
  ['storage.personal', {label: 'データ保存', title: '個人の会話データ', description: '本人とチャンネルごとに個人の会話データを読み書きする'}],
  ['storage.channel', {label: 'データ保存', title: 'チャンネルの共有データ', description: '実行したチャンネルの共有データを読み書きする'}],
  ['discord.messages.history', {label: '会話履歴', title: 'チャンネルの通常投稿と画像の記録', description: '管理者が有効にしたチャンネルで、新着投稿の本文・名前・ID・時刻・画像参照を保存する。次の呼びかけ時に履歴と画像を AI に送信できる'}],
  ['discord.messages.watch', {label: '通常の投稿', title: 'チャンネルの投稿検知', description: '管理者が開始したチャンネルで、メンションのない投稿も含めて新着本文を受け取り、元の投稿に返信できる'}],
  ['discord.mentions', {label: 'メンション・返信', title: 'メンションと返信への応答', description: '有効にしたチャンネルで Bot へのメンションと Bot 宛ての返信を受け取る'}],
  ['discord.actor', {label: '操作ユーザー', title: '操作したユーザーの ID', description: 'コマンドやボタン、フォームを操作した本人の Discord ユーザー ID を取得する'}],
  ['discord.message.menu', {label: 'メッセージメニュー', title: '投稿メニューからの起動', description: 'Discord の投稿メニューにコマンドを追加し、選んだ投稿の ID を受け取る'}],
  ['discord.message', {label: '投稿の参照', title: '指定した投稿の読み取り', description: '実行中のチャンネルにある投稿を ID で指定し、本文と投稿者の名前・ID・アイコンを取得する。連携先のツールにも渡せる'}],
  ['discord.profile', {label: 'メンバー情報', title: 'サーバー内のメンバー情報', description: 'ID で指定したメンバーの表示名、ユーザー名、アイコンを取得する'}],
  ['discord.files', {label: '添付ファイル', title: '投稿と返信元の添付ファイルの取得', description: 'コマンドや呼び出し元の投稿、返信元の添付ファイルを読み取り、指定した連携先に渡せる'}],
  ['files.exchange', {label: 'ファイル交換', title: '一時ファイルの読み書きと添付', description: '受け取ったファイルの内容を読み、作成したファイルを返信に添付したり別のツールに渡したりする'}],
  ['discord.context', {label: '発言者・画像', title: '発言者、返信元、添付画像の利用', description: '発言者やメンション先の名前・ID、投稿や操作の ID と時刻、返信元の本文や画像、添付・生成画像を会話に含める。連携先の AI にも送信できる'}],
  ['discord.attachments.urls', {label: '画像 URL', title: '添付画像の署名付き URL', description: '投稿・返信元・会話履歴の添付画像を開ける一時 URL を受け取る。連携先の AI にも渡せる。URL を知る人は期限内に画像を取得できる'}],
  ['discord.expressions.prepare', {label: '絵文字・スタンプ', title: '絵文字・スタンプの作成', description: '指定した画像を PNG に変換し、依頼者が追加ボタンを押したときだけサーバーに登録する。本人と Bot の両方にエクスプレッション作成権限が必要'}],
  ['discord.progress', {label: '進捗表示', title: '返信中の進捗表示', description: '処理中に返信を更新する。最終結果は同じメッセージに表示する'}],
  ['http.openai.responses', {label: 'OpenAI 送信', title: 'OpenAI への送信', description: '入力と会話履歴を api.openai.com/v1/responses に送信する（設定した API キーの利用料金が発生します）'}],
  ['user.settings', {label: 'データ保存', title: '個人設定の保存', description: 'この Guild の利用者ごとにプラグインの個人設定を保存する'}],
  ['discord.buttons', {label: 'ボタン', title: 'ボタン操作の受付', description: '応答にボタンを表示し、クリックを受け取る'}],
  ['discord.forms', {label: 'フォーム', title: 'フォーム入力の受付', description: 'フォームを開き、送信した人の入力を受け取る'}],
])

function levelBadge({level, scopes}, prefix = '') {
  const labels = new Set()
  for (const [id, rank] of Object.entries(scopes)) {
    if (rank !== level) continue
    const operation = operations.get(id)
    labels.add(id.includes('/') ? 'API 連携' : operation?.label ?? operation?.title ?? id)
  }
  if (!labels.size) labels.add(level === 0 ? '基本' : 'API 提供')
  return el('span', 'ui-badge' + (level === 3 ? ' ui-state--warning' : ''),
    prefix + 'L' + level + ' ' + [...labels].join('・'))
}

// Follow only the requested operation. The provider's other endpoints can have
// unrelated permissions, including external access.
function apiRoute(id, name, graph = installed) {
  const steps = new Map()
  const scopes = {}
  function visit(id, op) {
    const provider = graph.find(p => p.id === id)
    const key = id + ' / ' + op
    if (!provider || steps.has(key)) return
    const [api, method] = op.split('.')
    const endpoint = provider.provides.find(p => p.name === op ||
      (p.implements === api && p.name.split('.')[1] === method))
    if (!endpoint) return
    steps.set(key, {provider, endpoint, op})
    for (const use of endpoint.uses) {
      scopes[use] = provider.permissions.scopes[use]
      if (use.includes('/')) visit(provider.providers[use.split('.')[0]], use)
    }
  }
  visit(id, name)
  return {level: Math.max(1, ...Object.values(scopes)), scopes, steps: [...steps.values()]}
}

function permission(plugin, scope, providers = plugin.providers, showUsage = true, graph = installed) {
  const info = el('span', 'layout-stack permission-info')
  if (showUsage) {
    const from = plugin.commands.filter(c => c.uses?.includes(scope)).map(c => '/' + c.name)
    for (const action of plugin.actions ?? []) if (action.uses?.includes(scope)) from.push((action.title ? 'フォーム ' : 'ボタン ') + action.name)
    for (const op of plugin.provides ?? []) if (op.uses.includes(scope)) from.push(op.name)
    if (from.length) info.append(el('small', 'layout-cluster permission-usage', '使用箇所',
      ...from.map(name => el('code', '', name))))
  }
  if (!scope.includes('/')) {
    const operation = operations.get(scope)
    const heading = el('span', 'layout-cluster gap-half', el('strong', '', operation?.title ?? scope))
    if (operation?.title) heading.append(el('small', '', scope))
    if (operation) info.prepend(el('span', '', operation.description))
    info.prepend(heading)
    if (scope === 'api.optional') {
      for (const name of Object.keys(plugin.api_grants ?? {})) {
        const route = apiRoute(name.split('/')[0], name)
        info.append(el('span', 'layout-cluster gap-half', el('code', '', name),
          levelBadge(route, '呼び出し先 '), plugin.available_apis.includes(name) ? '' : '停止中'))
      }
    }
    return info
  }
  const route = apiRoute(providers?.[scope.split('.')[0]], scope, graph)
  const chain = el('span', 'layout-stack gap-half')
  for (const {provider, endpoint, op} of route.steps) {
    const stepInfo = el('span', 'layout-stack gap-half',
      el('small', '', '提供元　' + provider.id + ' v' + provider.version +
        '　' + (provider.source?.publisher ?? 'ローカル')))
    if (endpoint.name !== scope) stepInfo.prepend(el('strong', '', endpoint.name))
    if (endpoint.name !== op) stepInfo.append(el('small', '', '互換 API　' + op))
    chain.append(stepInfo)
    for (const use of endpoint.uses) {
      if (!use.includes('/')) stepInfo.append(el('span', '', operations.get(use)?.description ?? use))
    }
  }
  info.prepend(el('span', 'layout-cluster gap-half', el('strong', '', scope),
    route.steps.length ? levelBadge(route, '呼び出し先 ') : el('small', '', '提供元が未選択です')), chain)
  return info
}

function requiredOperations(req) {
  return Object.entries(req.operations)
    .map(([name, kind]) => name + ' → ' + (kind === 'json' ? 'JSON' : 'ファイル')).join('、')
    + (req.plugin ? '　' + req.plugin + ' ' + req.version : '')
}

function providerUrl(id, req) {
  const params = new URLSearchParams({guild: guild.id, for: id, api: req.api})
  for (const [name, kind] of Object.entries(req.operations)) params.append(kind, name)
  if (req.plugin) {
    params.set('plugin', req.plugin)
    params.set('version', req.version)
  }
  return '/registry?' + params
}

function providerSearch(params) {
  const operations = Object.create(null)
  for (const kind of ['json', 'file']) {
    for (const name of params.getAll(kind)) {
      if (Object.hasOwn(operations, name)) throw Error('API の操作名が重複しています。')
      operations[name] = kind
    }
  }
  return {id: params.get('for'), requirement: {
    api: params.get('api'), operations, plugin: params.get('plugin'), version: params.get('version')
  }}
}

function providerFields(plugin, current, submit) {
  const fields = el('section', 'layout-stack', el('h3', '', '必須 API の提供元'))
  const selects = new Map()
  const values = () => Object.fromEntries([...selects].map(([api, input]) => [api, input.value]))
  const {id, requires} = plugin
  submit.disabled = true
  async function load() {
    const message = el('small', '', '利用できる提供元を確認中…')
    fields.append(message)
    try {
      const candidates = await api(base() + '/providers', {id, requires})
      message.remove()
      for (const req of requires) {
        const link = el('a', '', '条件を満たすプラグインを探す')
        link.href = providerUrl(id, req)
        const info = el('small', '', requiredOperations(req))
        if (!candidates[req.api].length) {
          fields.append(el('div', 'ui-alert ui-state--warning',
            el('div', 'layout-stack gap-half', el('strong', '', req.api), info,
              el('p', '', 'この API の提供元を先に導入し、有効にしてください。'),
              el('div', '', link))))
          continue
        }
        const input = el('select', '')
        input.required = true
        input.add(new Option('提供元を選択してください', ''))
        for (const name of candidates[req.api]) {
          const target = installed.find(p => p.id === name)
          if (!target) throw Error('導入状況が変わりました。再読み込みしてください。')
          input.add(new Option(name + ' v' + target.version + '　' + (target.source?.publisher ?? 'ローカル'), name))
        }
        if (candidates[req.api].includes(current?.[req.api])) input.value = current[req.api]
        const label = el('label', 'ui-field', el('span', '', req.api), input)
        link.textContent = 'ほかの提供元を探す'
        fields.append(el('div', 'layout-stack gap-half', label,
          el('div', 'layout-cluster x-between gap-half', info, el('small', '', link))))
        selects.set(req.api, input)
      }
      if (selects.size === requires.length) submit.disabled = false
      else submit.before(el('small', '', '提供元の有効化が必要です'))
    } catch (error) {
      message.remove()
      fields.append(el('p', 'ui-alert ui-state--warning', error.message))
    }
  }
  load()
  return {fields, values}
}

function editProviders(plugin) {
  const next = el('button', 'ui-button-primary', '連携を確認')
  const {fields, values} = providerFields(plugin, plugin.providers, next)
  const form = el('form', 'layout-stack', fields, el('div', 'form-actions', next))
  const show = () => showDialog('提供元の変更', pluginContext(plugin), form)
  form.onsubmit = event => {
    event.preventDefault()
    const providers = values()
    confirmPermissions(plugin, sourceLabel(plugin), Object.keys(plugin.permissions.scopes).filter(s => s.includes('/')), '変更',
      () => change('/plugins/' + plugin.id + '/providers', {values: providers}, '提供元を変更しました。'), show, providers)
  }
  show()
}

function apiDetails(op) {
  return el('details', '', el('summary', '', '入出力の定義'),
    el('pre', '', JSON.stringify({parameters: op.parameters, output: op.output, result: op.result}, null, 2)))
}

function optionalApis(plugin) {
  const approved = Object.keys(plugin.api_grants)
  const available = new Set(plugin.available_apis)
  const section = el('section', 'layout-stack gap-half', el('h2', 'ui-heading-title', '任意 API'),
    el('small', '', '許可した操作だけを実行できます。提供元が停止しても、このプラグインは動作を続けます。'))
  const active = approved.filter(id => available.has(id))
  section.append(el('p', '', active.length ? active.join('、') : '利用中の任意 API はありません。'))
  const inactive = approved.filter(id => !available.has(id))
  if (inactive.length) section.append(el('small', '', '現在利用できません　' + inactive.join('、')))
  if (!approved.length && !available.size) {
    section.append(el('small', '', '任意 API を公開するプラグインを有効化すると、ここで選べます。'))
    return section
  }
  section.append(el('div', '', button('任意 API の許可を変更', () => {
    const fields = el('div', 'layout-stack api-options')
    const choices = new Map()
    for (const name of new Set([...available, ...approved])) {
      const [id] = name.split('/')
      const provider = installed.find(p => p.id === id)
      const op = provider.provides.find(op => op.name === name)
      const box = el('input', '')
      box.type = 'checkbox'
      box.checked = approved.includes(name)
      const label = el('label', 'dialog-choice', box,
        el('span', 'layout-stack gap-half',
          el('span', 'layout-cluster gap-half', el('strong', '', name),
            el('span', 'ui-badge', op.output === 'json' ? 'JSON' : 'ファイル'),
            levelBadge(apiRoute(id, name), '呼び出し先 ')),
          el('span', '', op.description)))
      const row = el('section', 'ui-panel layout-stack', label,
        el('small', '', '提供元　' + provider.id + ' v' + provider.version + '　' + sourceLabel(provider)))
      if (!available.has(name)) row.append(el('p', 'ui-alert ui-state--warning', '現在は停止中です。チェックを外すと許可を取り消します。'))
      if (op.uses.length) row.append(el('div', 'layout-stack gap-half', el('strong', '', '呼び出し先の権限'),
        ...op.uses.map(scope => permission(provider, scope, provider.providers, false))))
      row.append(apiDetails(op))
      fields.append(row)
      choices.set(name, {box, digest: provider.digest})
    }
    const save = action('許可を保存', () => {
      const values = Object.create(null)
      for (const [name, {box, digest}] of choices) if (box.checked) values[name] = digest
      return change('/plugins/' + plugin.id + '/apis', {values}, '任意 API の許可を更新しました。')
    })
    save.prepend(fields)
    showDialog('任意 API の許可', pluginContext(plugin),
      el('div', 'layout-stack gap-half', el('h3', '', '利用を許可する操作（最大 32 件）'),
        el('p', '', '選んだ提供元に入力が渡り、結果が ' + plugin.id + ' に返ります。外部送信の権限も確認してください。')), save)
  })))
  return section
}

function dependencies(plugin) {
  const section = el('section', 'layout-stack gap-half', el('h2', 'ui-heading-title', '必須 API'),
    el('small', '', '提供元が停止すると、このプラグインも停止します。復旧後に手動で有効化してください。'))
  for (const req of plugin.requires) {
    const {api} = req
    const target = installed.find(p => p.id === plugin.providers[api])
    const row = el('div', 'layout-cluster x-between', el('code', '', api))
    if (target) {
      const label = el('a', '', target.id + ' v' + target.version + (target.enabled ? '' : '（無効）'))
      label.href = manageLink(target).href
      row.append(label)
    } else row.append('未選択')
    section.append(row, el('small', '', requiredOperations(req)))
  }
  section.append(el('div', '', button('提供元を変更', () => editProviders(plugin))))
  return section
}

function affectedPlugins(id) {
  const affected = new Set([id])
  for (const target of affected) {
    for (const p of installed) {
      if (p.enabled && Object.values(p.providers ?? {}).includes(target)) affected.add(p.id)
    }
  }
  affected.delete(id)
  return [...affected]
}

function resourceDetails(plugin) {
  const {fuel, automatic, storage_kib, max_fuel, max_storage_kib} = plugin.budget
  const number = n => n.toLocaleString('ja-JP')
  const size = n => n >= 1024 && n % 1024 === 0 ? number(n / 1024) + ' MiB' : number(n) + ' KiB'
  const row = (label, value) => el('div', 'layout-cluster x-between gap-half', el('strong', '', label), el('span', '', value))
  const body = el('div', 'layout-stack gap-half',
    row('計算量' + (automatic ? '（自動）' : '（指定）'), number(fuel) + ' Fuel まで'),
    el('small', '', 'Wasm の実行 1 回あたり。Bot の上限は ' + number(max_fuel) + ' Fuel です。'))
  if (storage_kib) {
    const used = plugin.storage_bytes
    body.append(row('保存容量', used === undefined ? size(storage_kib) : size(Math.ceil(used / 1024)) + ' / ' + size(storage_kib)))
    if (used !== undefined) {
      const usage = el('meter', '')
      usage.setAttribute('aria-label', '保存容量の使用率')
      usage.max = storage_kib * 1024
      usage.value = used
      body.append(usage)
      if (used > usage.max) body.append(el('small', '', '上限を超えているため、保存量を増やせません。既存データは保持されています。'))
    }
    body.append(el('small', '', 'このサーバーの個人設定・個人記録・チャンネル記録で共有します。Bot の上限は ' + size(max_storage_kib) + ' です。'))
  }
  const details = el('details', '', el('summary', '', '計算量と保存容量'), body)
  details.open = plugin.availability === 'resource_exceeded' || plugin.storage_bytes > storage_kib * 1024
  return details
}

function availability(plugin) {
  if (plugin.availability === 'resource_exceeded') {
    const {fuel, max_fuel, storage_kib, max_storage_kib} = plugin.budget
    const limits = []
    if (fuel > max_fuel) limits.push('計算量')
    if (storage_kib > max_storage_kib) limits.push('保存容量')
    return 'Bot の' + limits.join('・') + 'の上限を超過'
  }
  if (plugin.availability === 'level_exceeded') return 'Bot の権限上限 L' + maxPermissionLevel + ' を超過'
  if (plugin.availability === 'official_only') return '公式ホスト限定'
  if (plugin.availability === 'unsupported') return '必要な API が未設定'
  if (plugin.availability === 'rejected') return '審査で却下'
  if (plugin.availability === 'pending_review') return 'このホストでは承認後に導入できます'
  if (plugin.availability !== 'available') return '提供不可'
  return ''
}

function openForm(modal, render) {
  const inputs = modal.fields.map(field => {
    const input = document.createElement('input')
    input.type = 'text'
    input.required = field.required
    input.maxLength = 4000
    input.placeholder = ' '
    input.name = 'field-' + field.name
    return el('label', 'ui-field', el('span', '', field.description + (field.required ? '（必須）' : '')), input)
  })
  const form = action('送信', async () => {
    const fields = Object.create(null)
    for (const {name} of modal.fields) {
      const value = form.elements.namedItem('field-' + name).value
      if (value) fields[name] = value
    }
    const result = await api(base() + '/interact', {custom_id: modal.custom_id, fields})
    dialog.close()
    render(result)
  })
  form.prepend(...inputs)
  showDialog(modal.title, form)
  form.querySelector('input').focus()
}

function testCommand(command) {
  const controls = el('div', 'layout-cluster gap-half')
  const answer = el('output', '')
  const form = editor(command.arguments, async args => {
    feedback(answer, '')
    controls.replaceChildren()
    const result = await api(base() + '/run', {command: command.name, arguments: args})
    if (result instanceof Blob) return result
    render(result)
  }, undefined, command.name)
  const output = form.querySelector('output')

  function render(result) {
    if (!result.buttons && controls.childElementCount) {
      feedback(answer, result.content)
      answer.scrollIntoView({block: 'nearest'})
      return
    }
    feedback(answer, '')
    feedback(output, result.content)
    controls.replaceChildren(...(result.buttons || []).map(item =>
      button(item.label, () => press(item.custom_id))))
  }

  async function press(custom_id) {
    const busy = $('#management')
    busy.inert = true
    try {
      const result = await api(base() + '/interact', {custom_id})
      if (result.form) openForm(result.form, render)
      else render(result)
    } catch (error) {
      feedback(answer, error.message, true)
    } finally {
      busy.inert = false
    }
  }
  return el('div', 'layout-stack gap-half', form, controls, answer)
}

function switchControl(label, input, checked, text) {
  label.className = 'ui-switch'
  input.type = 'checkbox'
  input.role = 'switch'
  input.className = 'ui-switch-input'
  input.checked = checked
  const track = el('span', 'ui-switch-track')
  track.setAttribute('aria-hidden', 'true')
  label.append(input, track, el('span', '', text))
}

function confirmStop(plugin, operation, affected) {
  const remove = operation === 'remove'
  const verb = remove ? '削除' : '無効化'
  const form = action(verb + 'する', () => change('/plugins/' + plugin.id + '/' + operation, {},
    plugin.id + ' を' + verb + 'しました。'), 'danger')
  form.firstElementChild.prepend(button('キャンセル', () => dialog.close()))
  if (affected.length) form.prepend(el('section', 'layout-stack gap-half',
    el('h3', '', '一緒に停止するプラグイン'),
    el('div', 'layout-cluster gap-half', ...affected.map(id => el('code', '', id))),
    el('p', '', '提供元が復旧したら、停止したプラグインを手動で有効にしてください。')))
  if (remove) form.prepend(el('p', 'ui-alert ui-state--warning', 'この Guild の設定と保存済みの Secret も削除されます。この操作は取り消せません。'))
  showDialog('プラグインの' + verb, pluginContext(plugin), form)
}

function missingProvider(plugin) {
  return plugin.requires?.find(r => !installed.some(p => p.id === plugin.providers[r.api] && p.enabled))
}

function enableSwitch(plugin) {
  const input = el('input', '')
  const label = el('label', '')
  input.id = 'enable-' + plugin.id
  input.setAttribute('aria-label', plugin.id + ' の有効化')
  const blocked = availability(plugin) || (plugin.fields.some(f => f.required && !f.configured) && '設定が必要') ||
    (missingProvider(plugin) && '連携先が必要')
  const text = plugin.enabled ? '有効' : blocked || (plugin.stopped_by ? '停止中' : '無効')
  switchControl(label, input, plugin.enabled, text)
  input.disabled = !plugin.enabled && Boolean(blocked)
  if (input.disabled) label.title = text + 'です。管理画面で確認してください。'
  input.onchange = async () => {
    const affected = plugin.enabled ? affectedPlugins(plugin.id) : []
    if (affected.length) {
      input.checked = plugin.enabled
      confirmStop(plugin, 'disable', affected)
      return
    }
    const message = $('#status')
    const management = $('#management')
    management.inert = true
    label.setAttribute('aria-busy', 'true')
    feedback(message, '')
    try {
      await api(base() + '/plugins/' + plugin.id + (input.checked ? '/enable' : '/disable'), {})
      await loadGuild()
      feedback(message, plugin.id + (input.checked ? ' を有効にしました。' : ' を無効にしました。'))
    } catch (error) {
      input.checked = plugin.enabled
      feedback(message, error.message, true)
    } finally {
      management.inert = false
      label.removeAttribute('aria-busy')
      const current = document.getElementById(input.id)
      if (current) current.focus({preventScroll: true})
      else if (!pluginId) filter.focus({preventScroll: true})
    }
  }
  return label
}

function manage(plugin) {
  const page = $('#plugin')
  const heading = $('#page-title')
  heading.textContent = plugin.id
  const unavailable = availability(plugin)
  const path = '/plugins/' + plugin.id
  const missing = plugin.fields.some(f => f.required && !f.configured)
  const blocked = missingProvider(plugin)
  const grants = Object.keys(plugin.permissions.scopes)
  const actions = $('#page-actions')
  actions.replaceChildren(enableSwitch(plugin))
  if (plugin.source) actions.append(button('更新を確認', () => checkUpdates(plugin)))
  actions.append(button('権限を確認', () => {
    showDialog('許可済みの権限', pluginContext(plugin), permissionList(plugin, grants),
      el('small', '', 'Bot の権限上限は L' + maxPermissionLevel + ' です。無効なプラグインは操作を実行できません。'))
  }))
  for (const link of page.querySelectorAll('a[download]')) URL.revokeObjectURL(link.href)
  page.replaceChildren(el('div', 'layout-stack gap-half', el('p', '', plugin.description), el('small', '', 'v' + plugin.version + '　' + sourceLabel(plugin))))
  if (unavailable) page.append(el('p', 'ui-alert ui-state--warning', unavailable + 'のため、現在は有効化・実行できません。'))
  else if (missing) page.append(el('p', 'ui-alert ui-state--warning', '必須項目を入力し、設定を保存すると有効化できます。'))
  if (blocked || plugin.stopped_by) {
    const reason = plugin.stopped_by ? plugin.stopped_by + ' の停止に伴い、自動停止しました。' : ''
    const help = blocked ? blocked.api + ' を提供するプラグインを有効化するか、提供元を変更してください。'
      : '提供元が利用可能です。スイッチで再度有効化してください。'
    page.append(el('p', 'ui-alert ui-state--warning', reason + help))
  }
  page.append(resourceDetails(plugin))
  if (plugin.requires?.length) page.append(dependencies(plugin))
  if (grants.includes('api.optional')) page.append(optionalApis(plugin))
  if (plugin.provides?.length) {
    const interfaces = el('section', 'layout-stack gap-half', el('h2', 'ui-heading-title', '提供する API'))
    for (const op of plugin.provides) {
      interfaces.append(el('div', 'layout-cluster x-between', el('code', '', op.name), op.output === 'json' ? 'JSON' : 'ファイル'))
      interfaces.append(el('small', '', op.description + (op.discoverable ? '　任意 API として選択可能' : '　必須 API 専用')), apiDetails(op))
      if (op.implements) interfaces.append(el('small', '', '互換 API　' + op.implements))
    }
    page.append(interfaces)
  }
  const settings = el('section', 'layout-stack', el('h2', 'ui-heading-title', '設定'))
  if (plugin.fields.length) {
    settings.append(editor(plugin.fields, values => change(path + '/settings', {values}, plugin.id + ' の設定を保存しました。'), plugin.groups))
  } else {
    settings.append(el('small', '', 'このプラグインには設定項目がありません。'))
  }
  page.append(settings)
  if (plugin.commands.length) {
    const commands = el('section', 'layout-stack', el('h2', 'ui-heading-title', 'コマンドのテスト'))
    if (!plugin.enabled && !unavailable) commands.append('有効化するとこの画面で実行できます。')
    if (plugin.enabled && plugin.fields.length) commands.append(el('small', '', '保存済みの設定で実行します。'))
    for (const command of plugin.commands) {
      const details = el('details', '', el('summary', '', '/' + command.name), el('p', '', command.description))
      if (plugin.enabled && !unavailable) details.append(testCommand(command))
      commands.append(details)
    }
    page.append(commands)
  }
  page.append(el('div', 'layout-cluster x-between remove-plugin', el('small', '', '削除すると設定と保存済みの Secret も消えます。'),
    button('削除', () => confirmStop(plugin, 'remove', affectedPlugins(plugin.id)), 'danger')))
  page.hidden = false
}

function commandRoots(plugin) {
  return [...new Set(plugin.commands.map(c => c.name.split(' ')[0]))]
}

function pluginContext(plugin, source = sourceLabel(plugin)) {
  return el('div', 'dialog-target',
    el('div', 'layout-stack gap-half',
      el('div', 'layout-cluster gap-half', el('strong', '', plugin.id), el('span', 'ui-badge', 'v' + plugin.version),
        levelBadge(plugin.permissions, '本体 ')),
      el('small', '', source)),
    guild.id ? guildIdentity(guild) : '')
}

function permissionList(plugin, grants, providers, consent = false, graph = installed) {
  const groups = el('div', 'layout-stack')
  const scopes = Object.fromEntries(grants.map(id => [id, plugin.permissions.scopes[id]]))
  for (let level = 0; level <= plugin.permissions.level; level++) {
    const list = el('div', 'layout-stack permission-list')
    for (const scope of grants.filter(id => scopes[id] === level)) {
      const info = permission(plugin, scope, providers, true, graph)
      if (consent) {
        const checkbox = el('input', '')
        checkbox.type = 'checkbox'
        checkbox.required = true
        list.append(el('label', 'dialog-choice', checkbox, info))
      } else list.append(info)
    }
    if (!consent && level === 1 && plugin.provides.length) {
      list.append(el('div', 'layout-stack permission-info',
        el('strong', '', 'ほかのプラグインへの API 提供'),
        el('span', '', '利用側で許可された操作を受け付けます。'),
        ...plugin.provides.map(op => el('code', '', op.name))))
    }
    if (!consent && level === 0 && plugin.permissions.level === 0) {
      list.append(el('p', '', 'コマンドへの応答は 1 回です。追加の権限はありません。'))
    }
    if (!list.childElementCount) continue
    groups.prepend(el('section', 'ui-panel layout-stack',
      el('h3', 'permission-heading', levelBadge({level, scopes})), list))
  }
  return groups
}

function confirmPermissions(plugin, source, grants, verb, install, back, providers) {
  const consent = action('許可して' + verb, install)
  const bar = consent.firstElementChild
  bar.prepend(button('詳細に戻る', back))
  consent.prepend(permissionList(plugin, grants, providers, true))
  showDialog('権限の確認', pluginContext(plugin, source),
    el('p', '', verb + 'するには、呼び出し先を含めて内容を確認し、操作ごとに許可してください。'), consent)
}

async function checkUpdates(plugin, digest) {
  const params = new URLSearchParams({revision})
  if (digest) params.set('digest', digest)
  const status = el('p', '', '審査済みのバージョンと API の組み合わせを確認しています…')
  const title = 'プラグインの更新'
  showDialog(title, pluginContext(plugin), status)
  try {
    const plan = await api(base() + '/updates/' + plugin.id + '?' + params)
    if (!status.isConnected) return
    if (!plan.length) {
      status.textContent = '利用できる新しい審査済みバージョンはありません。'
      return
    }
    const graph = installed.map(p => {
      const next = plan.find(pkg => pkg.id === p.id)
      return next ? {...p, ...next} : p
    })
    const changes = []
    const form = action(plan.length === 1 ? '許可して更新' : plan.length + ' 件を許可して更新', async () => {
      if (params.get('revision') !== revision) throw Error('構成が変更されました。更新内容を再確認してください。')
      await change('/updates', changes.map(read => read()), plan.map(p => p.id + ' v' + p.version).join('、') + ' に更新しました。')
    })
    const body = el('div', 'layout-stack')
    form.prepend(body)
    body.append(el('p', '', plan.length > 1
      ? '必須 API の互換性を保つため、次のプラグインを同時に更新します。1 件でも失敗すると、すべて元の状態を維持します。'
      : '設定と有効状態を引き継ぎます。新たに必要な権限を確認してください。'))
    for (const next of plan) {
      const {id, version, digest, publisher, aliases, providers, subscriptions} = next
      const old = installed.find(p => p.id === id)
      const grants = Object.keys(next.permissions.scopes)
      const prior = Object.keys(old.permissions.scopes)
      const added = grants.filter(key => !prior.includes(key))
      const removed = prior.filter(key => !grants.includes(key))
      const section = el('section', 'ui-panel layout-stack',
        el('div', 'layout-cluster x-between', el('h3', '', id), reviewBadge(next)),
        el('div', 'layout-cluster gap-half', el('small', '', 'v' + old.version + ' →'), el('strong', '', 'v' + version), el('small', '', '公開者　' + publisher)),
        el('p', '', next.publication.description))
      section.append(resourceDetails(next))
      body.append(section)
      for (const [api, provider] of Object.entries(providers)) {
        const target = graph.find(p => p.id === provider)
        section.append(el('div', 'layout-cluster gap-half', el('code', '', api), '提供元　' + provider + ' v' + target.version))
      }
      const lost = old.fields.filter(f => !next.fields.some(n => n.key === f.key && (n.kind === 'secret') === (f.kind === 'secret')))
      if (lost.length) section.append(el('p', 'ui-alert ui-state--warning', '引き継がれない設定　' + lost.map(f => f.key).join('、')))
      if (added.length) section.append(el('strong', '', '追加の権限を許可'), permissionList(next, added, providers, true, graph))
      else section.append(el('small', '', '追加の権限はありません。'))
      if (removed.length) section.append(el('small', '', '解除される権限　' + removed.join('、')))
      const same = grants.filter(key => prior.includes(key))
      if (same.length) section.append(el('details', '', el('summary', '', '継続する権限（' + same.length + '件）'), permissionList(next, same, providers, false, graph)))
      const renew = (label, entries) => {
        const input = el('input', '')
        input.type = 'checkbox'
        if (entries.length) section.append(el('label', 'dialog-choice', input,
          el('span', 'layout-stack gap-half', el('strong', '', label + '（任意）'), el('small', '', entries.join('、')))))
        return input
      }
      const keep = Object.fromEntries(Object.entries(old.api_grants).filter(([name, hash]) =>
        grants.includes('api.optional') && !grants.includes(name) && old.available_apis.includes(name) &&
        graph.some(p => p.id === name.split('/')[0] && p.digest === hash)))
      const tools = renew('任意 API を再許可', Object.keys(keep))
      const channelLabel = grants.includes('discord.messages.history')
        ? '通常投稿の本文・画像の記録を含めて購読を再許可'
        : 'チャンネルの購読を再許可'
      const channels = renew(channelLabel, Object.keys(subscriptions).map(key => key + '　/' + subscriptions[key]))
      if (Object.keys(old.api_grants).length || Object.keys(subscriptions).length) {
        section.append(el('small', '', '再許可しなかった連携と購読は解除されます。'))
      }
      changes.push(() => ({id, version, digest, publisher, aliases, providers, grants,
        api_grants: tools.checked ? keep : {}, subscriptions: channels.checked ? subscriptions : {}}))
    }
    for (const caller of installed.filter(p => !plan.some(n => n.id === p.id))) {
      const lost = Object.keys(caller.api_grants).filter(name => plan.some(n => n.id === name.split('/')[0]))
      if (lost.length) body.append(el('p', 'ui-alert ui-state--warning', caller.id + ' で再許可が必要になる API　' + lost.join('、')))
    }
    form.querySelector('.form-actions').prepend(button('キャンセル', () => dialog.close()))
    showDialog(title, guildIdentity(guild), form)
  } catch (error) {
    feedback(status, error.message, true)
  }
}

function review(plugin, file, manual = false) {
  const {publisher, id, version, digest} = plugin
  const previous = installed.find(item => item.id === id)
  const source = file ? 'ファイル　' + file.name : '公開者　' + plugin.publication.author.name + '　' + publisher
  const info = el('div', 'layout-stack gap-half', el('p', '', plugin.publication?.description ?? plugin.description))
  if (!file) info.append(el('div', 'layout-cluster x-between', reviewBadge(plugin), githubLink(plugin)))
  const distribution = el('details', '', el('summary', '', '配布情報'),
    el('strong', '', 'ダイジェスト'), el('p', '', el('code', '', digest)))
  if (previous) {
    info.append(el('small', '', '導入中のバージョン　' + previous.version))
    distribution.append(el('strong', '', '導入中のパッケージ'), el('p', '', sourceLabel(previous)))
  }
  const extra = el('div', 'ui-accordion', distribution, resourceDetails(plugin))
  if (plugin.fields.length) {
    const fields = el('div', 'layout-stack field-list')
    for (const field of plugin.fields) {
      fields.append(el('div', 'layout-stack gap-half',
        el('strong', '', field.key + (field.required ? '（必須）' : '')), el('small', '', field.description)))
    }
    extra.append(el('details', '', el('summary', '', '設定項目（' + plugin.fields.length + '件）'), fields))
  }
  if (plugin.provides?.length) {
    const apis = el('section', 'layout-stack gap-half', el('h3', '', '提供 API'))
    for (const op of plugin.provides) {
      const description = op.implements ? op.name + '（' + op.implements + ' 互換）' : op.name
      apis.append(el('div', '', el('code', '', description), op.discoverable ? '　任意利用可' : ''))
    }
    info.append(apis)
  }
  const details = el('div', 'layout-stack', pluginContext(plugin, source), info, extra)
  const title = 'パッケージの詳細'
  function back(trigger) {
    showDialog(title, details)
    trigger.focus()
  }
  showDialog(title, details)
  if (!guild.id) {
    details.append(el('small', '', '導入には管理できる Guild が必要です。'))
    return
  }
  if (previous?.digest === digest) {
    details.append('このバージョンは導入済みです。')
    return
  }
  if (previous && (file || !previous.source || previous.source.publisher !== publisher)) {
    details.append('配布元と公開者の一致を確認できません。入れ替えるには導入済みのプラグインを先に削除してください。設定と Secret も削除されます。')
    return
  }
  if (previous?.version === version) {
    details.append('同じバージョンのパッケージは差し替えできません。')
    return
  }

  const grants = Object.keys(plugin.permissions.scopes)
  const blocked = availability(plugin)
  if (blocked) {
    details.append(el('p', 'ui-alert ui-state--warning', blocked))
    if (grants.length) {
      const inspect = button('権限を確認', () => {
        showDialog('必要な権限', pluginContext(plugin, source), permissionList(plugin, grants),
          el('div', 'form-actions', button('詳細に戻る', () => back(inspect))))
      })
      details.append(el('div', 'form-actions', inspect))
    }
    return
  }
  if (previous && !manual && plugin.stats.review === 'approved') {
    details.append(el('p', '', '必須 API が変わる場合は、関連するプラグインもまとめて確認できます。'),
      el('div', 'form-actions',
        button('個別に設定', () => review(plugin, file, true)),
        button('更新を確認', () => checkUpdates(previous, digest), 'primary')))
    return
  }
  const verb = previous ? '更新' : '導入'
  const inputs = []
  let providers = {}
  async function install() {
    const aliases = Object.create(null)
    for (const {name, input} of inputs) {
      if (input.value !== name) aliases[name] = input.value
    }
    const message = id + ' を' + verb + 'しました。' + (previous ? '' : '「管理」から設定を確認して有効化できます。')
    if (file) {
      await change('/upload', file, message, {
        'X-Nelfie-Digest': digest, 'X-Nelfie-Aliases': JSON.stringify(aliases), 'X-Nelfie-Grants': JSON.stringify(grants),
        'X-Nelfie-Providers': JSON.stringify(providers)
      })
    } else {
      await change('/install', {publisher, id, version, digest, aliases, grants, providers}, message)
    }
  }
  const form = grants.length ? el('form', 'layout-stack') : action(verb + 'する', install)
  if (grants.length) {
    const next = el('button', 'ui-button-primary', '権限を確認')
    next.type = 'submit'
    form.append(el('div', 'form-actions', next))
    const links = plugin.requires?.length && providerFields(plugin, previous?.providers, next)
    if (links) form.prepend(links.fields)
    form.onsubmit = event => {
      event.preventDefault()
      if (links) providers = links.values()
      confirmPermissions(plugin, source, grants, verb, install, () => back(next), providers)
    }
  }
  const rows = el('div', 'layout-stack gap-0')
  if (plugin.commands.length) form.prepend(el('section', 'layout-stack gap-half', el('h3', '', 'コマンドの登録名'),
    el('small', '', '英小文字・数字・ハイフン・アンダースコアで 1〜32 文字。'), rows))
  const reserved = new Set(['web', 'plugins', ...installed.filter(p => p.id !== id).flatMap(commandRoots)])
  function validate() {
    const names = new Set(reserved)
    for (const {input, warning} of inputs) {
      const message = names.has(input.value) ? 'この名前は使用中です。別の名前を入力してください。' : ''
      input.setCustomValidity(message)
      input.setAttribute('aria-invalid', String(!input.validity.valid))
      warning.textContent = message
      names.add(input.value)
    }
  }
  for (const name of commandRoots(plugin)) {
    const commands = plugin.commands.filter(c => c.name.split(' ')[0] === name)
    const description = commands.length === 1 ? el('small', '', commands[0].description)
      : el('details', '', el('summary', '', 'サブコマンド（' + commands.length + '件）'),
        el('div', 'layout-cluster gap-half', ...commands.map(c => el('code', '', '/' + c.name))))
    const input = document.createElement('input')
    input.required = true
    input.type = 'text'
    input.pattern = '[a-z0-9_\\-]{1,32}'
    input.placeholder = ' '
    input.value = previous && Object.hasOwn(previous.aliases, name) ? previous.aliases[name] : name
    input.oninput = validate
    const warning = el('small', 'field-error')
    warning.id = 'warning-' + formId++
    input.setAttribute('aria-describedby', warning.id)
    inputs.push({name, input, warning})
    rows.append(el('div', 'layout-stack gap-half command-alias',
      el('label', 'ui-field', el('span', '', '/' + name + ' の登録名'), input), warning, description))
  }
  validate()
  form.prepend(...details.children)
  details.append(form)
}

function icon(name) {
  const span = el('span', '')
  span.dataset.icon = name
  span.setAttribute('aria-hidden', 'true')
  return span
}

function guildIdentity(item) {
  const avatar = el('span', 'avatar', Array.from(item.name)[0])
  avatar.setAttribute('aria-hidden', 'true')
  if (item.icon) {
    const image = new Image(40, 40)
    image.alt = ''
    image.onload = () => avatar.replaceChildren(image)
    image.src = 'https://cdn.discordapp.com/icons/' + item.id + '/' + encodeURIComponent(item.icon) + '.webp?size=128'
  }
  return el('span', 'guild-identity', avatar, el('span', 'guild-label',
    el('strong', '', item.name), el('small', '', 'ID ' + item.id)))
}

function chooseGuild(guilds) {
  const input = el('input', '')
  input.type = 'search'
  input.placeholder = '名前・ID で検索'
  input.setAttribute('aria-label', 'Guild を検索')
  const list = el('nav', 'layout-stack gap-0 guild-list')
  for (const item of guilds) {
    const link = el('a', 'ui-index-link', guildIdentity(item))
    link.href = destination(item.id)
    if (item.id === guild.id) {
      link.setAttribute('aria-current', 'true')
      link.append(el('span', 'ui-badge ui-state--accent', '選択中'))
      link.onclick = event => {
        event.preventDefault()
        dialog.close()
      }
    }
    list.append(link)
  }
  const noMatch = el('p', '', '一致する Guild がありません。')
  noMatch.hidden = true
  input.oninput = () => {
    const query = input.value.trim().toLowerCase()
    for (const [index, item] of guilds.entries()) {
      list.children[index].hidden = !(item.name.toLowerCase().includes(query) || item.id.includes(query))
    }
    noMatch.hidden = Boolean(list.querySelector('a:not([hidden])'))
  }
  showDialog('Guild を選択', input, list, noMatch)
}

function pluginTitle(plugin) {
  return el('div', 'plugin-title', icon('puzzle'), el('div', '',
    el('div', 'layout-cluster gap-half', el('strong', '', plugin.id), el('small', '', 'v' + plugin.version),
      levelBadge(plugin.permissions)),
    el('small', '', plugin.publisher || plugin.description)))
}

function manageLink(plugin) {
  const open = el('a', 'ui-button-secondary', '管理')
  open.href = '/guilds/' + guild.id + '/plugins/' + plugin.id
  open.setAttribute('aria-label', plugin.id + ' を管理')
  open.prepend(icon('settings'))
  return open
}

function installedRow(plugin) {
  const commands = el('div', 'command-list layout-cluster gap-half',
    ...plugin.commands.slice(0, 2).map(c => el('code', '', '/' + c.name)))
  if (!plugin.commands.length) commands.append(el('small', '', 'API 提供のみ'))
  if (plugin.commands.length > 2) commands.append(el('small', '', '+' + (plugin.commands.length - 2)))
  return el('div', 'plugin-row', pluginTitle(plugin), commands, enableSwitch(plugin), manageLink(plugin))
}

function providedApis(plugin) {
  const names = new Set()
  for (const op of plugin.provides) {
    names.add(op.name.split('.')[0])
    if (op.implements) names.add(op.implements)
  }
  return [...names]
}

async function loadRegistry() {
  const params = new URLSearchParams(location.search)
  if (!moderation && params.has('for')) {
    const clear = el('a', '', 'API 条件を解除')
    clear.href = $('#registry-link').href
    const summary = $('#provider-search')
    const request = providerSearch(params)
    packages = await api(base() + '/registry', request)
    summary.replaceChildren(el('div', 'layout-stack gap-half',
      el('strong', '', request.id + ' が必要とする API の提供元'),
      el('div', 'layout-cluster gap-half', el('code', '', request.requirement.api),
        el('small', '', requiredOperations(request.requirement)))), clear)
    summary.hidden = false
    return
  }
  packages = await api(guild.id && !moderation ? base() + '/registry' : '/api/registry')
}

function listed(plugin) {
  return plugin.stats.review === 'approved' || (plugin.stats.review === 'pending' && $('#pending').checked)
}

function updateApiFilter() {
  const visible = packages.filter(listed)
  const previous = apiFilter.value
  apiFilter.replaceChildren(new Option('すべての API', ''))
  const requirements = new Map()
  for (const plugin of guild.id ? [...visible, ...installed] : []) {
    for (const req of plugin.requires) {
      const url = providerUrl(plugin.id, req)
      if (!requirements.has(url)) {
        requirements.set(url, plugin.id + ' v' + plugin.version + ' 用　' + req.api)
      }
    }
  }
  const required = el('optgroup', '')
  required.label = 'プラグインの必須条件'
  for (const [url, label] of requirements) required.append(new Option(label, url))
  const provided = el('optgroup', '')
  provided.label = '提供する API（互換を含む）'
  const names = new Set(visible.flatMap(providedApis))
  for (const name of [...names].sort()) provided.append(new Option(name, name))
  if (requirements.size) apiFilter.append(required)
  if (names.size) apiFilter.append(provided)
  if (names.has(previous)) apiFilter.value = previous
  apiFilter.hidden = !requirements.size && !names.size
  apiFilter.onchange = () => {
    if (requirements.has(apiFilter.value)) location.assign(apiFilter.value)
    else render()
  }
}

function setupAdmin(status = $('#status')) {
  $('#admin').hidden = false
  const input = el('input', '')
  switchControl($('#admin-toggle'), input, me.admin, '管理者モード')
  $('#admin-toggle').title = '管理対象の全 Guild、審査、通報にアクセスできます。'
  input.onchange = async () => {
    input.disabled = true
    try {
      await api('/api/admin-mode', {enabled: input.checked})
      if (input.checked) location.reload()
      else location.replace('/')
    } catch (error) {
      input.checked = me.admin
      input.disabled = false
      feedback(status, error.message, true)
    }
  }
  if (me.admin && writable) {
    const link = $('#moderation-link')
    link.href = '/registry?' + new URLSearchParams({guild: guild.id, moderate: 'pending'})
    link.hidden = false
  }
}

function reviewBadge(plugin) {
  const state = plugin.stats.review
  return el('span', 'ui-badge ' + (state === 'approved' ? 'ui-state--success' : 'ui-state--warning'),
    {approved:'審査済み', pending:'未審査', rejected:'却下'}[state])
}

function githubLink(plugin) {
  const link = el('a', '', 'GitHub でソースを見る')
  link.href = plugin.publication.github
  link.target = '_blank'
  link.rel = 'noopener noreferrer'
  return link
}

function publisherInfo(plugin) {
  const {author} = plugin.publication
  const {good, bad} = plugin.stats.author_score
  const avatar = el('span', 'avatar', Array.from(author.name)[0])
  avatar.setAttribute('aria-hidden', 'true')
  if (author.id === 'nelfie' || author.avatar) {
    const image = new Image(32, 32)
    image.alt = ''
    image.onload = () => avatar.replaceChildren(image)
    image.src = author.id === 'nelfie' ? '/nelfie.png'
      : 'https://cdn.discordapp.com/avatars/' + author.id.slice(8) + '/' + author.avatar + '.webp?size=64'
  }
  return el('div', 'publisher layout-cluster gap-half', avatar,
    el('div', '', el('strong', '', author.name), el('small', '', '公開者の累計　Good ' + good + '　Bad ' + bad)))
}

function registryAction(action, data = {}) {
  return api('/api/registry/community', {action, ...data})
}

function publishPlugin() {
  const zip = el('input', '')
  zip.type = 'file'
  zip.accept = '.zip'
  const github = el('input', '')
  github.type = 'url'
  github.placeholder = 'https://github.com/owner/repository'
  const description = el('textarea', '')
  description.rows = 4
  description.maxLength = 500
  description.placeholder = 'どんな機能があるか、利用に必要な設定など'
  const preview = el('div', 'layout-stack gap-half')
  const form = action('公開する', async () => {
    const repo = github.value.trim().replace(/\/$/, '')
    if (!/^https:\/\/github\.com\/[\w-]+\/[\w.-]+$/.test(repo)) throw Error('GitHub リポジトリの URL を指定してください。')
    const encoded = Array.from(new TextEncoder().encode(description.value.trim()), b => b.toString(16).padStart(2, '0')).join('')
    await api('/api/registry/publish', zip.files[0], {'X-Nelfie-Github': repo, 'X-Nelfie-Description': encoded})
    dialog.close()
    if (new URLSearchParams(location.search).has('for')) {
      location.assign($('#registry-link').href + (guild.id ? '&' : '?') + 'pending=1')
      return
    }
    search.value = filter.value = ''
    $('#pending').checked = true
    await loadGuild()
    feedback($('#status'), 'プラグインを公開しました。現在は審査待ちです。')
  })
  const submit = form.querySelector('button')
  submit.disabled = true
  zip.onchange = async () => {
    submit.disabled = true
    const file = zip.files[0]
    preview.replaceChildren()
    if (!file) return
    try {
      feedback(form.querySelector('output'), '')
      if (file.size > 8 * 1024 * 1024) throw Error('ZIP は 8 MiB 以内にしてください。')
      preview.textContent = 'パッケージを確認中…'
      const plugin = await api('/api/registry/inspect', file)
      if (zip.files[0] !== file) return
      description.value = plugin.description
      preview.replaceChildren(el('div', 'layout-cluster gap-half', el('strong', '', plugin.id + ' v' + plugin.version), levelBadge(plugin.permissions)))
      submit.disabled = false
    } catch (error) {
      if (zip.files[0] !== file) return
      preview.replaceChildren()
      feedback(form.querySelector('output'), error.message, true)
    }
  }
  for (const input of [zip, github, description]) input.required = true
  form.prepend(el('small', '', me.user + ' として公開します。公開後に同じバージョンのファイルは差し替えられません。'),
    el('label', 'ui-field', el('span', '', 'プラグイン ZIP（最大 8 MiB）'), zip), preview,
    el('label', 'ui-field', el('span', '', 'GitHub リポジトリ URL'), github),
    el('label', 'ui-field', el('span', '', '説明（500 文字まで）'), description),
    el('small', '', '審査が終わるまでは「未審査も表示」を選んだ人にのみ表示されます。'))
  showDialog('プラグインを公開', form)
}

function releaseHeader(plugin) {
  return el('div', 'layout-cluster gap-half release-heading', el('strong', '', plugin.id),
    el('code', '', 'v' + plugin.version), reviewBadge(plugin), levelBadge(plugin.permissions))
}

function reportPlugin(plugin) {
  const reason = el('textarea', '')
  reason.rows = 5
  reason.placeholder = '例）投票を作成すると、説明にない外部リンクが送られてきます。'
  reason.required = true
  reason.maxLength = 1000
  const count = el('small', '', '0 / 1,000')
  const form = action('通報を送信', async () => {
    await registryAction('report', {digest: plugin.digest, reason: reason.value.trim()})
    dialog.close()
    feedback($('#status'), plugin.id + ' の通報を受け付けました。管理者が内容を確認します。')
  })
  const submit = form.querySelector('button')
  submit.disabled = true
  reason.oninput = () => {
    count.textContent = reason.value.length + ' / 1,000'
    submit.disabled = !reason.value.trim()
  }
  form.prepend(el('section', 'layout-stack gap-half', releaseHeader(plugin), publisherInfo(plugin)),
    el('section', 'layout-stack gap-half',
      el('label', 'ui-field', el('span', '', '通報理由（必須）'), reason),
      el('div', 'layout-cluster x-between gap-half', el('small', '', 'トークンや個人情報は記入しないでください。'), count)),
    el('small', '', '理由とあなたのアカウント ID が管理者に届きます。通報は全プラグインを通じて 1 時間に 1 回までです。'))
  showDialog('プラグインを通報', form)
}

function rating(plugin) {
  const row = el('div', 'rating layout-cluster gap-half')
  for (const vote of ['good', 'bad']) {
    const selected = plugin.stats.vote === vote
    const name = vote === 'good' ? 'Good' : 'Bad'
    const item = button(name + ' ' + plugin.stats.score[vote], async () => {
      row.inert = true
      try {
        feedback($('#status'), '')
        await registryAction('vote', {digest: plugin.digest, vote: selected ? null : vote})
        await loadGuild()
        document.getElementById(item.id)?.focus({preventScroll:true})
      } catch (error) {
        row.inert = false
        feedback($('#status'), error.message, true)
      }
    }, selected ? 'primary' : 'secondary')
    item.id = vote + '-' + plugin.id
    item.setAttribute('aria-pressed', String(selected))
    item.disabled = !writable || plugin.publisher === me.profile.id
    item.title = item.disabled ? (writable ? '自分のプラグインは評価できません' : '読み取り専用') : (selected ? '評価を取り消す' : name + ' と評価する')
    row.append(item)
  }
  return row
}

function registryItem(versions) {
  const card = el('article', 'ui-panel registry-item')
  const select = el('select', '')
  select.setAttribute('aria-label', versions[0].id + ' のバージョン')
  for (const plugin of versions) {
    const label = 'v' + plugin.version + (plugin.stats.review === 'pending' ? '（未審査）' : '')
    select.add(new Option(label, plugin.digest, false, selectedVersions.get(plugin.id) === plugin.digest))
  }
  const head = el('div', 'layout-cluster x-between gap-half', el('strong', '', versions[0].id),
    versions.length > 1 ? select : el('small', '', 'v' + versions[0].version))
  const body = el('div', 'release')
  card.append(head, body)
  function update() {
    const plugin = versions[select.selectedIndex]
    const current = installed.find(item => item.id === plugin.id)
    const same = current?.digest === plugin.digest
    const next = same ? packages.find(o => o.id === plugin.id && o.update) : undefined
    const state = same ? (current.enabled ? '有効' : '導入済み・無効') : current ? '導入中 v' + current.version : ''
    const badges = el('div', 'layout-cluster gap-half', reviewBadge(plugin), levelBadge(plugin.permissions))
    const actions = el('div', 'layout-cluster x-between gap-half', rating(plugin),
      same ? manageLink(current) : button('詳細を見る', () => review(plugin)))
    const meta = el('div', 'layout-cluster x-between gap-half', publisherInfo(plugin))
    if (writable) meta.append(button('通報', () => reportPlugin(plugin), 'quiet'))
    const info = el('div', 'command-list layout-cluster gap-half',
      ...plugin.commands.slice(0, 2).map(c => el('code', '', '/' + c.name)),
      ...providedApis(plugin).map(name => el('code', '', name)))
    if (state) badges.append(el('small', '', state))
    if (availability(plugin)) badges.append(el('small', '', availability(plugin)))
    if (same) info.append(githubLink(plugin))
    if (next || plugin.update) {
      const target = next || plugin
      badges.append(el('span', 'ui-badge ui-state--accent', '更新可' + (same ? ' v' + target.version : '')))
      actions.append(button('更新を確認', () => checkUpdates(current, target.digest), 'primary'))
    }
    body.replaceChildren(badges, el('p', '', plugin.publication.description), info, meta, actions)
  }
  select.onchange = () => {
    selectedVersions.set(versions[0].id, select.value)
    update()
  }
  update()
  return card
}

function reportDetails(report) {
  const time = new Date(report.created * 1000).toLocaleString('ja-JP')
  return el('section', 'report-details layout-stack gap-half',
    el('div', 'layout-cluster x-between gap-half', el('strong', '', '通報 #' + report.id), el('small', '', time)),
    el('p', 'report-reason', report.reason), el('small', '', '通報者　' + report.reporter))
}

function resolveReport(plugin, report) {
  const form = action('対応済みにする', async () => {
    await registryAction('resolve', {id:report.id})
    dialog.close()
    await loadGuild()
    feedback($('#status'), '通報 #' + report.id + ' を対応済みにしました。')
  })
  showDialog('通報の対応を完了', releaseHeader(plugin), reportDetails(report),
    el('p', '', 'この通報を未対応の一覧から外します。プラグインの審査状態は変わりません。'), form)
}

function moderatePlugin(plugin, reports) {
  const {digest, stats} = plugin
  const info = el('section', 'layout-stack', releaseHeader(plugin),
    el('div', 'layout-cluster x-between', publisherInfo(plugin), githubLink(plugin)),
    el('p', '', plugin.publication.description))
  const details = el('div', 'ui-accordion', resourceDetails(plugin))
  if (plugin.commands.length) details.append(el('details', '', el('summary', '', 'コマンド（' + plugin.commands.length + '）'),
    ...plugin.commands.map(c => el('p', '', el('code', '', '/' + c.name), '　' + c.description))))
  if (plugin.requires.length) details.append(el('details', '', el('summary', '', '必須 API'),
    ...plugin.requires.map(req => el('p', '', el('code', '', req.api), '　' + requiredOperations(req)))))
  if (plugin.provides.length) details.append(el('details', '', el('summary', '', '提供 API'),
    ...plugin.provides.map(op => el('div', '', op.name, apiDetails(op)))))
  details.append(el('details', '', el('summary', '', 'パッケージの識別情報'),
    el('p', '', '公開者 ID　', plugin.publisher), el('p', '', 'SHA-256　', el('code', '', digest))))
  const actions = el('div', 'form-actions')
  for (const [review, label, explanation] of [
    ['rejected', '却下する', 'このバージョンの掲載と新規導入を停止します。公式ホストでは、このバージョンと依存するプラグインが停止します。'],
    ['pending', '審査待ちに戻す', '審査済みの一覧から外します。公式ホストで審査が必要な場合は、このバージョンと依存するプラグインが停止します。'],
    ['approved', '承認する', 'このバージョンを審査済みとして掲載します。各 Guild への導入や有効化は行いません。']
  ]) {
    if (stats.review === review) continue
    actions.append(button(label, () => {
      const form = action(label, async () => {
        await registryAction('review', {digest, review})
        dialog.close()
        await loadGuild()
        feedback($('#status'), plugin.id + ' v' + plugin.version + ' の審査状態を変更しました。')
      }, review === 'approved' ? 'primary' : 'danger')
      form.firstElementChild.prepend(button('戻る', () => moderatePlugin(plugin, reports), 'quiet'))
      showDialog('審査結果の確認', info, el('p', '', explanation), form)
    }, review === 'approved' ? 'primary' : 'secondary'))
  }
  showDialog('バージョンの審査', info, ...reports.map(reportDetails), details,
    el('section', 'layout-stack', el('h3', '', '要求する権限'), permissionList(plugin, Object.keys(plugin.permissions.scopes))), actions)
}

async function showModeration() {
  const params = new URLSearchParams(location.search)
  const labels = {pending:'審査待ち', reports:'未対応の通報', approved:'審査済み', rejected:'却下'}
  const tab = Object.hasOwn(labels, params.get('moderate')) ? params.get('moderate') : 'pending'
  const section = $('#moderation')
  const {reports} = await registryAction('reports')
  const tabs = el('nav', 'ui-tabs')
  tabs.setAttribute('aria-label', '審査と通報の一覧')
  const list = el('div', 'layout-stack')
  const input = el('input', '')
  input.type = 'search'
  input.value = section.querySelector('input')?.value || ''
  input.placeholder = tab === 'reports' ? '名前・通報者・理由で検索' : '名前・バージョン・公開者で検索'
  input.setAttribute('aria-label', input.placeholder)
  const count = el('small', '')
  count.setAttribute('role', 'status')
  for (const [id, name] of Object.entries(labels)) {
    const total = id === 'reports' ? reports.length : packages.filter(p => p.stats.review === id).length
    const link = el('a', 'ui-tab', name, el('span', 'ui-count', String(total)))
    params.set('moderate', id)
    link.href = '/registry?' + params
    if (tab === id) link.setAttribute('aria-current','page')
    tabs.append(link)
  }
  const byDigest = new Map(packages.map(p => [p.digest, p]))
  const rows = tab === 'reports'
    ? reports.sort((a,b) => b.created - a.created).map(report => ({plugin:byDigest.get(report.digest), report}))
    : packages.filter(plugin => plugin.stats.review === tab).map(plugin => ({plugin}))
  function draw() {
    const q = input.value.trim().toLowerCase()
    const items = []
    for (const {plugin, report} of rows) {
      const data = [plugin.id, 'v' + plugin.version, plugin.publication.author.name, plugin.publisher, plugin.digest,
        report?.reporter, report?.reason, report?.id]
      if (!data.join(' ').toLowerCase().includes(q)) continue
      const related = reports.filter(r => r.digest === plugin.digest)
      const header = releaseHeader(plugin)
      if (!report && related.length) header.append(el('span', 'ui-badge ui-state--warning', '未対応の通報 ' + related.length + ' 件'))
      const controls = el('div', 'layout-cluster gap-half',
        button(tab === 'pending' ? '審査する' : '審査内容を見る', () => moderatePlugin(plugin, related), tab === 'pending' ? 'primary' : 'secondary'))
      if (report) controls.append(button('対応済みにする', () => resolveReport(plugin, report), 'primary'))
      items.push(el('article', 'ui-panel layout-stack review-row', header,
        report ? reportDetails(report) : el('p', '', plugin.publication.description),
        el('div', 'layout-cluster x-between review-controls', publisherInfo(plugin), controls)))
    }
    count.textContent = items.length + ' / ' + rows.length + ' 件'
    if (!items.length) {
      const empty = el('div', 'ui-panel layout-stack', q ? '検索条件に一致する項目はありません。' : labels[tab] + 'の項目はありません。')
      if (q) empty.append(button('検索を解除', () => { input.value = ''; draw(); input.focus() }, 'quiet'))
      items.push(empty)
    }
    list.replaceChildren(...items)
  }
  input.oninput = draw
  draw()
  section.replaceChildren(el('small', '', 'レジストリ全体が対象です。審査結果はバージョンごとに適用されます。'),
    tabs, el('div', 'layout-cluster x-between gap-half review-search', input, count), list)
  section.hidden = false
}

function render() {
  const query = search.value.trim().toLowerCase()
  const matches = plugin => [plugin.id, plugin.description, plugin.publisher, plugin.publication?.description, plugin.publication?.author.name, ...plugin.commands.map(c => '/' + c.name), ...(plugin.provides ?? []).flatMap(op => [op.name, op.implements ?? ''])]
    .some(value => value?.toLowerCase().includes(query))
  const matchesFilters = plugin => matches(plugin) && (!apiFilter.value || providedApis(plugin).includes(apiFilter.value))
  let count
  let pending = false
  if (registryPage) {
    const installedOnly = filter.value === 'installed'
    const updates = filter.value === 'updates'
    const onlyNew = filter.value === 'new'
    const current = new Map(installed.map(p => [p.id, p]))
    const groups = new Map()
    for (const plugin of packages) {
      const existing = current.get(plugin.id)
      if (installedOnly && existing?.digest !== plugin.digest) continue
      if (updates && !plugin.update) continue
      if (onlyNew && existing) continue
      if (!installedOnly && !listed(plugin)) {
        if (!updates && plugin.stats.review === 'pending' && matchesFilters(plugin)) pending = true
        continue
      }
      // Pick the newest visible release before searching. Older versions belong to All.
      if (onlyNew && groups.has(plugin.id)) continue
      if (!groups.has(plugin.id)) groups.set(plugin.id, [])
      groups.get(plugin.id).push(plugin)
    }
    const cards = [...groups.values()].map(versions => versions.filter(matchesFilters))
      .filter(versions => versions.length).map(registryItem)
    if (installedOnly && $('#provider-search').hidden) {
      for (const plugin of installed) {
        if (!groups.has(plugin.id) && matchesFilters(plugin)) {
          cards.push(el('article', 'ui-panel registry-item',
            el('div', 'layout-cluster x-between', el('strong', '', plugin.id), el('small', '', 'v' + plugin.version)),
            el('small', '', sourceLabel(plugin)), el('p', '', plugin.description), manageLink(plugin)))
        }
      }
    }
    count = cards.length
    $('#result-count').textContent = count + ' 件'
    $('#pending').parentElement.hidden = installedOnly || updates
    $('#review-note').textContent = installedOnly ? '無効なものも含め、現在導入しているバージョンを表示します。'
      : updates ? '現在の連携を保ったまま更新できる、審査済みの最新安定バージョンです。'
      : $('#pending').checked ? '未審査のバージョンも表示しています。' : '審査済みのバージョンのみ表示しています。'
    $('#results').replaceChildren(...cards)
  } else {
    const items = installed.filter(p => matchesFilters(p) && (!filter.value || p.enabled === (filter.value === 'enabled')))
    count = items.length
    const labels = ['プラグイン名', 'コマンド', '状態', ''].map(label => el('span', '', label))
    const header = el('div', 'plugin-row plugin-head', ...labels)
    $('#installed').replaceChildren(...(items.length ? [header, ...items.map(installedRow)] : []))
  }
  const empty = $('#empty')
  empty.hidden = count > 0
  if (count) return
  if (pending) {
    empty.replaceChildren('審査済みの候補はありません。', button('未審査も表示', () => {
      $('#pending').checked = true
      $('#pending').onchange()
    }))
  } else if (filter.value || query || apiFilter.value) {
    const message = registryPage && filter.value === 'updates' && !query && !apiFilter.value
      ? '更新できるプラグインはありません。' : '条件に合うプラグインがありません。'
    empty.replaceChildren(message, button('絞り込みを解除', () => {
      search.value = filter.value = apiFilter.value = ''
      render()
      search.focus()
    }, 'quiet'))
  } else if (!$('#provider-search').hidden) {
    empty.replaceChildren('この Bot で利用できる提供元がレジストリにありません。')
  } else if (registryPage) {
    empty.replaceChildren('公開中のプラグインはありません。')
  } else {
    const link = el('a', 'ui-button-secondary', 'パッケージレジストリを開く')
    link.href = $('#registry-link').href
    empty.replaceChildren('この Guild にはまだプラグインがありません。', link)
  }
}

// Only refresh the registration notice. Rebuilding the page would discard unsaved settings.
let syncTimer
function showRegistration(state) {
  const notice = $('#discord-status')
  const roots = state.plugins.filter(p => !pluginId || p.id === pluginId).flatMap(p => Object.entries(p.discord))
  const names = status => roots.filter(([, value]) => value === status).map(([name]) => '/' + name).join('、')
  const pending = names('pending') || (state.discord_sync === 'pending' && 'Guild のコマンド一覧')
  const retrying = names('retrying') || (state.discord_sync === 'retrying' && 'Guild のコマンド一覧')
  const messages = []
  if (retrying) messages.push(retrying + ' の Discord 登録に失敗しました。自動で再試行します。')
  if (pending) messages.push('Discord と同期中　' + pending)
  const message = messages.join('\n')
  if (!message && notice.dataset.sync) feedback(notice, 'Discord との同期が完了しました。')
  if (message && notice.dataset.sync !== message) toast(notice, message, retrying ? 'warning' : 'accent')
  notice.dataset.sync = message
  if (pending || retrying) {
    const check = async () => {
      try {
        const next = await api(base())
        if (state.revision !== revision) return
        if (next.revision !== revision) {
          feedback(notice, '構成が変更されました。再読み込みしてください。', true)
          return
        }
        showRegistration(next)
      } catch (error) {
        if (state.revision !== revision) return
        feedback(notice, error.message, true)
        if (error.retryAfter > 0) syncTimer = setTimeout(check, error.retryAfter * 1000)
      }
    }
    syncTimer = setTimeout(check, pending ? 1000 : 5000)
  }
}

async function loadGuild() {
  clearTimeout(syncTimer)
  toast($('#discord-status'), '')
  delete $('#discord-status').dataset.sync
  workspace.inert = true
  $('#error').hidden = true
  upload.disabled = true
  try {
    if (!guild.id || moderation) {
      installed = []
      await loadRegistry()
      if (moderation) await showModeration()
      else {
        updateApiFilter()
        render()
        $('#catalog').hidden = false
      }
      return
    }
    if (registryPage) await loadRegistry()
    const state = await api(base())
    for (const [id, label] of Object.entries(state.operations ?? {})) operations.set(id, {label: '公式 API 送信', description: label})
    installed = state.plugins
    maxPermissionLevel = state.max_permission_level
    $('#permission-limit').textContent = 'Bot の上限 L' + maxPermissionLevel
    revision = state.revision
    if (!registryPage) showRegistration(state)
    if (pluginId) {
      const plugin = installed.find(p => p.id === pluginId)
      if (!plugin) throw Error('この Guild には該当のプラグインが導入されていません。')
      manage(plugin)
      return
    }
    upload.disabled = false
    if (registryPage) {
      if ($('#provider-search').hidden) updateApiFilter()
    } else {
      const enabled = installed.filter(p => p.enabled)
      $('#count').textContent = installed.length
      $('#enabled').textContent = enabled.length
      $('#commands').textContent = enabled.reduce((sum, p) => sum + p.commands.length, 0)
      $('#summary').hidden = false
    }
    render()
    $('#catalog').hidden = false
  } catch (error) {
    $('#moderation').hidden = $('#summary').hidden = $('#catalog').hidden = $('#plugin').hidden = true
    if (pluginId) $('#page-actions').replaceChildren()
    $('#error').replaceChildren(error.message, button('再読み込み', loadGuild))
    if (registryPage && new URLSearchParams(location.search).has('for')) {
      const reset = el('a', '', 'API 条件を解除')
      reset.href = $('#registry-link').href
      $('#error').append(reset)
    }
    $('#error').hidden = false
  } finally {
    workspace.inert = false
  }
}

function chooseFile() {
  const form = $('#upload-template').content.firstElementChild.cloneNode(true)
  form.onsubmit = async event => {
    event.preventDefault()
    const file = form.querySelector('input').files[0]
    dialog.inert = true
    try {
      review(await api('/api/inspect', file), file)
    } catch (error) {
      feedback(form.querySelector('output'), error.message, true)
    } finally {
      dialog.inert = false
    }
  }
  showDialog('ZIP から導入', guildIdentity(guild), form)
}

async function start() {
  const [identity] = await Promise.all([api('/api/me'), stylesReady])
  me = identity
  if (registryPage || me.admin) writable = await api('/api/registry/access')
  if (moderation && !(me.admin && writable)) {
    location.replace('/registry')
    return
  }
  $('#logout').onclick = async () => {
    try {
      await api('/auth/logout', {})
      location.replace('/')
    } catch (error) { feedback($('#status'), error.message, true) }
  }
  const requested = registryPage ? new URLSearchParams(location.search).get('guild') : location.pathname.split('/')[2]
  guild = requested ? me.guilds.find(g => g.id === requested) : me.guilds[0]
  if (!requested && !me.guilds.length) {
    if (!registryPage) return location.replace('/registry')
    guild = {id: '', name: '公開プラグイン'}
    $('#guild').hidden = $('#guild-link').hidden = $('#permission-guide').hidden = true
  }
  if (!guild) {
    session.textContent = requested ? 'この Guild を管理する権限がありません。' : '管理できる Guild がありません。'
    if (me.can_admin && !me.admin) {
      session.textContent = 'この Guild を開くには管理者モードをオンにしてください。'
      setupAdmin(session)
      welcome.append($('#admin'))
    }
    const back = el('a', 'ui-button-secondary', 'Guild 管理に戻る')
    back.href = '/'
    if (!me.guilds.length) {back.href = '/registry'; back.textContent = 'レジストリへ'}
    welcome.append(back, $('#logout'))
    return
  }
  if (guild.id && !requested) history.replaceState(null, '', destination(guild.id))
  $('#user').textContent = me.user
  $('#guild').replaceChildren(guildIdentity(guild), icon('down'))
  $('#guild').onclick = () => chooseGuild(me.guilds)
  if (moderation) $('#guild').hidden = true
  $('#guild-link').href = '/guilds/' + guild.id
  $('#registry-link').href = $('#browse').href = guild.id ? '/registry?guild=' + guild.id : '/registry'
  $(moderation ? '#moderation-link' : registryPage ? '#registry-link' : '#guild-link').setAttribute('aria-current', 'page')
  if (me.can_admin) setupAdmin()
  $('#installed').hidden = $('#browse').hidden = registryPage
  if (pluginId) {
    $('#back').hidden = false
    $('#back a').href = $('#guild-link').href
    $('#page-title').textContent = pluginId
    $('#page-actions').replaceChildren()
  }
  $('#results').hidden = !registryPage
  if (registryPage) {
    $('#page-title').textContent = moderation ? '審査・通報' : 'パッケージレジストリ'
    if (writable && !moderation) $('#page-actions').append(button('プラグインを公開', publishPlugin, 'primary'))
    $('#registry-options').hidden = false
    $('#pending').checked = new URLSearchParams(location.search).get('pending') === '1'
    $('#pending').onchange = () => {
      if ($('#provider-search').hidden) updateApiFilter()
      render()
    }
    $('#section-title').textContent = '公開プラグイン'
    $('#result-count').hidden = false
    search.placeholder = '名前・公開者・API で検索'
    filter.replaceChildren(new Option('すべて', ''), new Option('導入済み', 'installed'), new Option('更新可', 'updates'), new Option('未導入', 'new'))
    filter.hidden = !guild.id
  }
  document.title = $('#page-title').textContent + (moderation ? '' : ' · ' + guild.name) + ' · Nelfie'
  search.oninput = filter.onchange = render
  upload.hidden = !me.local || registryPage || Boolean(pluginId)
  upload.onclick = chooseFile
  await loadGuild()
  if (me) {
    welcome.hidden = true
    workspace.hidden = false
  }
}
// Show feedback before the server returns the next document, including keyboard navigation.
document.addEventListener('click', event => {
  const link = event.target.closest('a[href]')
  if (!link || link.target || link.hasAttribute('download') || link.origin !== location.origin ||
      link.hash || event.defaultPrevented || event.button || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return
  if (dialog.open) dialog.close()
  workspace.hidden = true
  $('#loading').hidden = welcome.hidden = false
})
window.addEventListener('pageshow', event => {
  if (event.persisted) location.reload()
})
start().catch(error => {
  if (me === null) return
  feedback(session, error.message, true)
  welcome.append(button('再読み込み', () => location.reload()))
}).finally(() => { $('#loading').hidden = true })
