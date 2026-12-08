// Makes reference\status-effects.tsv: every status effect's picture and what it does to the stats of whoever has it,
// from StatusData, CStatusData and CIconData_Status (client files: Shield\*.sbin, the same as the server's):
//   id   stackType   maxStack   icon file   correct table (ID,Type,Value;... as MiCorrectTbl has them; may be empty)
//   description (the client's, line breaks written \n)
// The server adds a status's correct table once, or once per stack when stackType is 2 (comp_hack
// ActiveEntityState::GetAdditionalCorrectTbls). What a status does through tokusei (the server's SStatusData) is not
// here: that list is NewMoon's own and lives in the sealed data (reference\sealed, entry sstatus.xml).
//
//   node reference\clientdata-scripts\statuseffects.mjs <smt-decoded\server> [reference dir]
//
// Node only (no Python on this PC). Reads the three decoded XMLs; writes nothing anywhere else.
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const [decoded, outDir = 'reference'] = process.argv.slice(2);
if (!decoded) {
  console.error('usage: node statuseffects.mjs <smt-decoded\\server> [reference dir]');
  process.exit(2);
}
const read = (f) => readFileSync(join(decoded, f), 'utf8');
const member = (o, n) => { const m = o.match(new RegExp(`<member name="${n}">([^<]*)<`)); return m ? m[1].trim() : ''; };
const cdata = (o, n) => { const m = o.match(new RegExp(`<member name="${n}"><!\\[CDATA\\[([\\s\\S]*?)\\]\\]>`)); return m ? m[1] : ''; };
const icons = new Map(read('CIconData_Status.xml').split('<object name="MiCIconData">').slice(1).map((o) => [member(o, 'ID'), cdata(o, 'value')]));
const cstatus = read('CStatusData.xml').split('<object name="MiCStatusData">').slice(1);
const iconOf = new Map(cstatus.map((o) => [member(o, 'ID'), icons.get(member(o, 'iconID')) || '']));
// the game's description, one line (line breaks written \n), as the client's status tooltip has it
const descOf = new Map(cstatus.map((o) => [member(o, 'ID'), cdata(o, 'desc').replace(/\r/g, '').replace(/\t/g, ' ').trim().replace(/\n/g, '\\n')]));
const rows = [];
for (const o of read('StatusData.xml').split('<object name="MiStatusData">').slice(1)) {
  const id = member(o, 'id');
  if (!id) continue;
  const tbl = (o.split('<member name="correctTbl">')[1] || '').split('<member name="basic">')[0];
  const entries = tbl.split('<object name="MiCorrectTbl">').slice(1).map((c) => [member(c, 'ID'), member(c, 'Type'), member(c, 'Value')].join(','));
  rows.push([id, member(o, 'stackType'), member(o, 'maxStack'), iconOf.get(id) || '', entries.join(';'), descOf.get(id) || '']);
}
rows.sort((a, b) => Number(a[0]) - Number(b[0]));
const head = '#status id\tstackType (2: counted once per stack)\tmaxStack\ticon file (Interface\\tga or tga2, from CStatusData iconID)\tcorrect table (ID,Type,Value;...) from StatusData.xml\tthe game\'s description (CStatusData desc, line breaks written \\n)\n';
writeFileSync(join(outDir, 'status-effects.tsv'), head + rows.map((r) => r.join('\t')).join('\n') + '\n');
console.log(`status-effects.tsv: ${rows.length} statuses, ${rows.filter((r) => r[4]).length} with a stat table, ${rows.filter((r) => r[3]).length} with a picture`);
