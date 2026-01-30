#!/usr/bin/env bun
import Delta from 'quill-delta';
import { TextDocument } from 'vscode-languageserver-textdocument';
import {
  CodeAction,
  CodeActionKind,
  createConnection,
  Diagnostic,
  DiagnosticSeverity,
  NotificationType,
  ProgressType,
  TextDocuments,
  TextDocumentSyncKind,
  TextEdit,
} from 'vscode-languageserver/node';

type LooseObject = { [K: string]: any };
type DiagnosticData = '' | { title: string; newText: string };

// third-party
class Grammarly {
  // connect
  ws!: WebSocket;
  recv!: () => AsyncGenerator<LooseObject, void, void>;
  events: (MessageEvent | CloseEvent | Event)[] = [];
  last_text = '';
  constructor(
    public doc: TextDocument,
    public retry = 5,
  ) {}
  async connect() {
    const token = Date.now();
    connection.sendProgress(progressType, token, {
      kind: 'begin',
      title: 'Grammarly',
      message: 'connecting',
    });

    // init
    this.events.length = 0;
    this.last_text = '';
    const ws = (this.ws = new WebSocket('wss://capi.grammarly.com/freews', {
      headers: {
        origin: 'chrome-extension://kbfnbcaeplbcioakkpcpgfkobkghlhen',
        cookie: (await fetch('https://grammarly.com/')).headers
          .getSetCookie()
          .map((c) => c.split(';')[0])
          .join(';'),
        'user-agent':
          'Mozilla/5.0 (Macintosh; Intel Mac OS X 10.14; rv:68.0) Gecko/20100101 Firefox/68.0',
      },
    }));

    // read stream
    let resolve: Function | null = null;
    const push = (e: (typeof this.events)[0]) => {
      if (resolve) {
        resolve();
        resolve = null;
      }
      this.events.push(e);
      if ('data' in e) {
        L.info(`ws recv: ${e.data}`);
      } else if ('code' in e) {
        L.info(`ws close: ${e.code} ${e.reason}`);
        this.connect();
      } else {
        L.error(`ws error`);
      }
    };
    ws.addEventListener('message', push);
    ws.addEventListener('close', push);
    ws.addEventListener('error', push);
    this.recv = async function* (this: Grammarly) {
      while (true) {
        this.events.length === 0 && (await new Promise((r) => (resolve = r))); // wait new event
        const e = this.events.shift()!;
        if ('data' in e) {
          yield JSON.parse(e.data);
        } else return;
      }
    };

    // wait open
    await new Promise<void>((resolve, reject) => {
      ws.onopen = () => ((ws.onopen = null), resolve());
      ws.onerror = () => ((ws.onerror = null), reject());
    });
    L.info(`ws open`);
    connection.sendProgress(progressType, token, {
      kind: 'report',
      message: 'starting',
    });

    // wait start
    await this.send({
      docid: 'dfad0927-7b35-e155-6de9-4a107053da35-43543554345', // random uuid v4
      client: 'extension_chrome',
      clientVersion: '14.924.2437',
      clientSupports: [
        'free_clarity_alerts',
        'free_occasional_premium_alerts',
        'readability_check',
        'filler_words_check',
        'sentence_variety_check',
      ],
      extDomain: 'editpad.org',
      dialect: 'american',
      action: 'start',
      id: 0,
    });
    for await (const data of this.recv()) {
      if (data.action === 'start') break;
      else throw Error('Failed to start');
    }
    L.info(`biz start`);
    connection.sendProgress(progressType, token, {
      kind: 'end',
      message: 'started',
    });

    return this;
  }
  async send(data: LooseObject) {
    if (this.ws.readyState === WebSocket.CLOSED) await this.connect();
    const text = JSON.stringify(data);
    L.info(`ws send: ${text}`);
    this.ws.send(text);
  }

  // check
  #diagnostic_map: Record<
    string,
    Diagnostic & { offset: { begin: number; end: number } }
  > = {};
  async diagnostic(delta?: Delta) {
    const new_text = this.doc.getText();
    if (new_text === this.last_text) return;

    // send submit_ot
    delta ??= new Delta([{ insert: this.last_text }]).diff(
      new Delta([{ insert: new_text }]),
    );
    await this.send({
      deltas: [delta],
      doc_len: this.last_text.length,
      action: 'submit_ot',
      id: 0,
    });

    const token = Date.now();
    connection.sendProgress(progressType, token, {
      kind: 'begin',
      title: 'Grammarly',
      message: 'checking',
    });

    // modify diagnostics range
    let diagnostics = Object.values(this.#diagnostic_map);
    const changed_begin = (delta.ops[0]?.retain ?? 0) as number;
    const changed_len = delta.ops.reduce(
      (acc, e) => acc + ((e.insert ?? '') as string).length - (e.delete ?? 0),
      0,
    );
    for (const diag of diagnostics) {
      if (diag.offset.begin > changed_begin + changed_len) {
        diag.range = {
          start: this.doc.positionAt((diag.offset.begin += changed_len)),
          end: this.doc.positionAt((diag.offset.end += changed_len)),
        };
      }
    }
    connection.sendDiagnostics({ uri: this.doc.uri, diagnostics });

    // recv messages
    for await (const data of this.recv()) {
      // L.info(`biz data: ${JSON.stringify(data)}`);
      if (data.action === 'finished') {
        // diagnostics
        diagnostics = Object.values(this.#diagnostic_map);
        connection.sendDiagnostics({ uri: this.doc.uri, diagnostics });

        L.info(`biz ok: diags ${diagnostics.length}`);
        connection.sendProgress(progressType, token, {
          kind: 'end',
          message: data.score + ' score',
        });
        break;
      }

      if (data.action === 'error') {
        L.error(`biz error: ${data.details}`);
        connection.sendProgress(progressType, token, {
          kind: 'end',
          message: data.error,
        });
        break;
      }

      if (data.action === 'remove') {
        delete this.#diagnostic_map[data.id];
        continue;
      }

      if (data.action !== 'alert') continue;
      const newText: string = data.replacements.join('');
      const severity = impact2severity[data.impact];
      this.#diagnostic_map[data.id] = {
        offset: { begin: data.begin, end: data.end },
        range: {
          start: this.doc.positionAt(data.begin),
          end: this.doc.positionAt(data.end),
        },
        severity: severity ?? DiagnosticSeverity.Information,
        code: data.title,
        message: data.explanation.replace('<p>', '').trim(),
        data: (newText && {
          title: data.minicardTitle + (': ' + newText),
          newText,
        }) satisfies DiagnosticData,
      };
    }

    // update last_text
    this.last_text = new_text;
  }
}

// server
const G_MAP: Record<string, Promise<Grammarly>> = {};
const documents = new TextDocuments(TextDocument);
const progressType = new ProgressType<
  | { kind: 'begin'; title: string; message: string }
  | { kind: 'end' | 'report'; message: string }
>();
const impact2severity: Record<string, DiagnosticSeverity> = {
  critical: DiagnosticSeverity.Error,
  advanced: DiagnosticSeverity.Warning,
};
const debounce = <P extends unknown[]>(
  fn: (...e: P) => void,
  delay: number,
) => {
  let timer: Timer | null = null;
  return (...e: P) => {
    if (timer != null) {
      clearTimeout(timer);
      timer = null;
    }
    timer = setTimeout(fn, delay, ...e);
  };
};
const connection = createConnection(process.stdin, process.stdout);
const L = connection.console;

connection.onInitialize((_) => ({
  capabilities: {
    textDocumentSync: {
      openClose: true,
      change: TextDocumentSyncKind.Incremental,
      save: true,
    },
    codeActionProvider: true,
  },
}));
connection.onCodeAction((params) => {
  const uri = params.textDocument.uri;
  const actions: CodeAction[] = [];
  for (const e of params.context.diagnostics) {
    const data: DiagnosticData = e.data;
    if (!data) continue;
    actions.push({
      title: data.title,
      kind: CodeActionKind.QuickFix,
      diagnostics: [e],
      edit: {
        changes: {
          [uri]: [{ range: e.range, newText: data.newText }],
        },
      },
    });
  }
  return actions;
});

documents.onDidOpen(async (e) => {
  L.info(`ls open`);
  const uri = e.document.uri;
  await (G_MAP[uri] = new Grammarly(e.document).connect());
  // await g.diagnostic(new Delta([{ insert: e.document.getText() }]));
});
documents.onDidClose(async (e) => {
  L.info(`ls close`);
  const uri = e.document.uri;
  (await G_MAP[uri]!).ws.close();
  delete G_MAP[uri];
});
documents.onDidChangeContent(
  debounce(async (e) => {
    L.info(`ls change`);
    const uri = e.document.uri;
    const g = await G_MAP[uri];
    if (!g) throw Error(`g not found`);
    await g.diagnostic();
  }, 1500),
);
documents.onDidSave(async (e) => {
  L.info(`ls save`);
  // const uri = e.document.uri;
  // const g = await G_MAP[uri];
  // if (!g) throw Error(`g not found`);
  // await g.diagnostic();
});

documents.listen(connection);
connection.listen();
