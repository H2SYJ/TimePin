import { heroui } from '@heroui/theme';

/** @type {import('tailwindcss').Config} */
export default {
  darkMode: ['class'],
  content: [
    './index.html',
    './src/**/*.{ts,tsx}',
    './node_modules/@heroui/theme/dist/**/*.{js,ts,jsx,tsx}',
  ],
  theme: {
    extend: {
      colors: {
        border: 'hsl(var(--border))',
        ring: 'hsl(var(--ring))',
      },
      borderRadius: {
        lg: '10px',
        xl: '14px',
        '2xl': '18px',
        '3xl': '22px',
      },
      fontFamily: {
        sans: [
          'Segoe UI',
          'PingFang SC',
          'Hiragino Sans GB',
          'Microsoft YaHei',
          'Noto Sans CJK SC',
          'Source Han Sans SC',
          'WenQuanYi Micro Hei',
          'sans-serif',
        ],
      },
    },
  },
  plugins: [heroui({ themes: {
    light: { colors: { background: '#f4f5f7', foreground: '#18202b', content1: '#ffffff', divider: '#ccd1d8', primary: { DEFAULT: '#225392', foreground: '#ffffff' } } },
    dark: { colors: { background: '#141820', foreground: '#edf1f5', content1: '#1c222c', divider: '#37404d', primary: { DEFAULT: '#a6c8ff', foreground: '#122542' } } },
  } })],
};
