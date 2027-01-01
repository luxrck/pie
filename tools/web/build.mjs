// Ship a local, CSP-compatible build. No router, global reset, fonts or network loader.
import { build, transform } from 'esbuild';
import { readFileSync, writeFileSync } from 'node:fs';

const read = path => readFileSync('node_modules/' + path, 'utf8');
const components = ['panel', 'sheet', 'popover', 'sortable'];
const modules = ['device', 'support', 'resize', 'touch', 'store'];
const { version } = JSON.parse(read('framework7/package.json'));
const header = '/*! Framework7 ' + version + ' · MIT · see framework7.LICENSE */';
const output = '../../web/framework7.';
const imports = [...modules, ...components].map(name => {
  const dir = modules.includes(name) ? 'modules' : 'components';
  return `import ${name} from './node_modules/framework7/${dir}/${name}/${name}.js';`;
});
await build({
  stdin: {
    resolveDir: process.cwd(),
    contents: `
      import App from './node_modules/framework7/components/app/app-class.js';
      ${imports.join('\n')}
      App.use([${[...modules, ...components].join(',')}]);
      // Pie supplies a static palette. Don't inject a runtime <style> into the document.
      window.Framework7 = class extends App { setColors() {} };
    `,
  },
  bundle: true,
  minify: true,
  target: 'es2021',
  banner: { js: header },
  outfile: output + 'js',
});

// Reuse the theme's page entry transitions without a second navigation stack.
const base = read('framework7/framework7.css');
const transitions = base.match(/^\.(ios|md) \.router-transition-(forward \.page-next|backward \.page-previous) \{[^}]+\}|^@keyframes (ios|md)-page-(next|previous)-to-current \{[\s\S]*?^\}/gm);
if (transitions.length !== 8) throw Error('Check the Framework7 page transitions');
const glass = base.match(/--f7-glass-[a-z-]*:[^;]+;/g);
const colors = glass.filter(s => !s.includes('-thumb:'));
if (colors.length !== 4) throw Error('Check the Framework7 glass palette');
const css = [
  `.ios{${colors.slice(0, 2).join('')}} .ios.dark{${colors.slice(2).join('')}}`,
  ...transitions,
  ...components.map(name => read('framework7/components/' + name + '/' + name + '.css')),
].join('\n');
writeFileSync(output + 'css', header + '\n' + (await transform(css, { loader: 'css', minify: true })).code);
writeFileSync(output + 'LICENSE', ['framework7', 'dom7', 'ssr-window', 'dom7/node_modules/ssr-window']
  .map(name => name + '\n' + read(name + '/LICENSE').trim().replace(/ +$/gm, '')).join('\n\n') + '\n');
