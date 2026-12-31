module.exports = {
  content: ['./desktop-ui/index.html', './desktop-ui/*.{js,mjs}', './desktop-ui/builtins/**/*.mjs'],
  darkMode: 'class',
  theme: {
    extend: {
      fontFamily: {
        sans: ['Inter', 'system-ui', '-apple-system', 'sans-serif'],
        mono: ['JetBrains Mono', 'monospace'],
      },
      colors: {
        rust: { 50: '#fff5f2', 100: '#ffe6de', 500: '#f97316', 600: '#ea580c' },
      },
    },
  },
};
