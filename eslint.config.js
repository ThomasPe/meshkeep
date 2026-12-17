// @ts-check
import js from '@eslint/js';
import tseslint from 'typescript-eslint';
import reactHooks from 'eslint-plugin-react-hooks';
import reactRefresh from 'eslint-plugin-react-refresh';
import globals from 'globals';
import noLiteralText from './scripts/eslint-no-literal-text.mjs';

export default tseslint.config(
  { ignores: ['dist/**', 'target/**', 'node_modules/**', 'src-tauri/**', 'test-results/**', 'playwright-report/**'] },
  js.configs.recommended,
  ...tseslint.configs.recommended,
  {
    files: ['**/*.{ts,tsx}'],
    languageOptions: { globals: { ...globals.browser, ...globals.node } },
    plugins: { 'react-hooks': reactHooks, 'react-refresh': reactRefresh },
    rules: {
      ...reactHooks.configs.recommended.rules,
      // React Compiler advisories: the app does not compile with it, and its effects set
      // state on purpose (loading states, cache hits); revisit when the compiler is adopted
      'react-hooks/set-state-in-effect': 'off',
      'react-hooks/refs': 'off',
      'react-hooks/incompatible-library': 'off',
      // stores and hooks live next to the component they serve; only HMR of those files is coarser
      'react-refresh/only-export-components': 'off',
      // tsc already enforces unused locals; `_`-prefixed names are deliberate
      '@typescript-eslint/no-unused-vars': ['error', { argsIgnorePattern: '^_', varsIgnorePattern: '^_', caughtErrors: 'none' }],
      '@typescript-eslint/no-explicit-any': 'off',
      '@typescript-eslint/no-non-null-assertion': 'off',
      'no-empty': ['error', { allowEmptyCatch: true }],
    },
  },
  {
    // rule 5: every user-facing string goes through t(). The rule is the project's own
    // (scripts/eslint-no-literal-text.mjs), so it costs no dependency.
    files: ['src/**/*.tsx'],
    plugins: { meshkeep: { rules: { 'no-literal-text': noLiteralText } } },
    rules: {
      // the same in every language: addresses, a file name, and a language's own name in the
      // language list
      'meshkeep/no-literal-text': ['error', { allow: ['^https?://', '^github\\.com/', '^project\\.yaml$', '^(Deutsch|English)$'] }],
    },
  },
);
