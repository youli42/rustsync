import { copyFile, mkdir, readFile, writeFile } from 'node:fs/promises';

const output = new URL('../desktop-ui/assets/', import.meta.url);
const modules = new URL('../node_modules/', import.meta.url);
await mkdir(output, { recursive: true });

const lucide = await readFile(new URL('lucide/dist/umd/lucide.min.js', modules), 'utf8');
await writeFile(new URL('lucide.min.js', output), lucide.replace(/\n?\/\/# sourceMappingURL=.*(?:\r?\n)?$/, '\n'));
await copyFile(new URL('lucide/LICENSE', modules), new URL('lucide-LICENSE.txt', output));

for (const [family, sizes] of [['inter', [400, 500, 600, 700]], ['jetbrains-mono', [400, 500, 600]]]) {
  const font = new URL(`@fontsource/${family}/`, modules);
  for (const size of sizes) {
    const name = `${family}-latin-${size}-normal.woff2`;
    await copyFile(new URL(`files/${name}`, font), new URL(name, output));
  }
  await copyFile(new URL('LICENSE', font), new URL(`${family}-LICENSE.txt`, output));
}

await copyFile(new URL('diff/dist/diff.min.js', modules), new URL('diff.min.js', output));
await copyFile(new URL('diff/LICENSE', modules), new URL('diff-LICENSE.txt', output));
