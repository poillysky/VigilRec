// 前端静态门禁：只查「会出错」的规则，不管排版。
// 排版由项目既有约定（紧凑单行模板 + Tailwind）决定，加格式化规则只会产生噪音。
import js from '@eslint/js'
import pluginVue from 'eslint-plugin-vue'
import tseslint from 'typescript-eslint'
import globals from 'globals'

export default tseslint.config(
  { ignores: ['dist/**', 'node_modules/**', 'public/**'] },
  js.configs.recommended,
  ...tseslint.configs.recommended,
  ...pluginVue.configs['flat/essential'],
  {
    files: ['**/*.{ts,vue}'],
    languageOptions: {
      globals: { ...globals.browser },
    },
  },
  {
    // `.vue` 的 <script setup lang="ts"> 交给 TS parser，模板仍由 vue-eslint-parser 解析。
    files: ['**/*.vue'],
    languageOptions: {
      parserOptions: { parser: tseslint.parser },
    },
  },
  {
    rules: {
      // 组件名带目录前缀的写法（`views/settings/RecordSection.vue`）已足够区分，
      // 不强制「模板里必须多单词」这类命名风格。
      'vue/multi-word-component-names': 'off',
      // 未使用参数在接口实现/事件回调里很常见，用 TS 的 noUnusedParameters 兜。
      '@typescript-eslint/no-unused-vars': [
        'error',
        { argsIgnorePattern: '^_', varsIgnorePattern: '^_' },
      ],
      // 图表/拓扑这类数据组装允许显式 any 之外的宽松写法，但禁止隐式 any 漏网。
      '@typescript-eslint/no-explicit-any': 'warn',
    },
  },
)
