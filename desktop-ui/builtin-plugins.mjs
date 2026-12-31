import {inkReader} from './builtins/ink-reader.mjs';

const adapters=new Map([['example.ink-reader',inkReader]]);
export const scriptAdapter=id=>adapters.get(id);

export {builtinPage} from './builtin-pages.mjs';
