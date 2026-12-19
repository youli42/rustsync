// This trusted worker only exchanges serialized values with QuickJS.
// No browser functions, module loader, or host objects are injected into the VM.
import variant from '@jitl/quickjs-singlefile-cjs-release-sync';
import { newQuickJSWASMModuleFromVariant } from 'quickjs-emscripten-core';

// Components and closures stay inside QuickJS.
const sdkSource = `
  const sdk = (() => {
    const components = new Map();
    const h = (tag, props = {}, children = []) => ({...props, tag, children});
    const use = (name, props = {}, children = []) => {
      const render = components.get(name);
      if (!render) throw Error('Unknown component');
      return render(props, children);
    };
    return Object.freeze({
      h, use,
      define(name, render) {
        if (typeof render !== 'function' || components.has(name)) throw Error('Invalid component');
        components.set(name, render);
        return (props, children) => use(name, props, children);
      },
      read: (index, offset = 0, length = 65536) => ({index, offset, length, format:'bytes'}),
      readText: (index, offset = 0, length = 32768) => ({index, offset, length, format:'text'}),
      media: (props = {}) => h('media', props)
    });
  })();
`;

const engine = newQuickJSWASMModuleFromVariant(variant);
let vm;
function evaluate(source) {
  const r = vm.evalCode(source, 'plugin.js', {type:'global'});
  if (r.error) {
    r.error.dispose();
    throw Error('插件执行出错或已超时，请检查脚本和资源用量。');
  }
  try {
    if (vm.typeof(r.value) !== 'string') throw Error('脚本没有返回界面。');
    const value = vm.getString(r.value);
    if (value.length > 262144) throw Error('单次返回的界面过大。');
    return value;
  } finally { r.value.dispose(); }
}

self.onmessage = async ({data}) => {
  try {
    if (data.start) {
      if (vm) throw Error('插件已启动。');
      vm = (await engine).newContext();
      vm.runtime.setMemoryLimit(32 * 1024 * 1024);
      vm.runtime.setMaxStackSize(512 * 1024);
    }
    const deadline = performance.now() + 350;
    vm.runtime.setInterruptHandler(() => performance.now() > deadline);
    if (data.start) {
      // The script defines createPlugin(context), returning a synchronous event handler.
      evaluate('"use strict";\n' + data.source + '\n;if(typeof createPlugin!=="function") throw Error(); "ok"');
      if (data.check) { self.postMessage({checked:true}); return; }
      evaluate(sdkSource + 'const __handle = createPlugin(' + JSON.stringify(data.context) + ',sdk); "ok"');
    }
    const text = evaluate('JSON.stringify(__handle(' + JSON.stringify(data.event) + '))');
    self.postMessage({frame:JSON.parse(text)});
  } catch (e) {
    self.postMessage({error:String(e.message || e).slice(0,300)});
  }
};
