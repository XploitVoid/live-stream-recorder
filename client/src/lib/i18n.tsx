/* eslint-disable react-refresh/only-export-components */
import { createContext, useCallback, useContext, useEffect, useMemo, useState } from 'react'
import type { ReactNode } from 'react'
import en, { type TranslationKey, type TranslationDict } from './locales/en'

export type { TranslationKey, TranslationDict }

export const SUPPORTED_LANGS = [
  { code: 'en', badge: 'EN', label: 'English' },
  { code: 'th', badge: 'TH', label: 'ภาษาไทย' },
  { code: 'ja', badge: 'JA', label: '日本語' },
  { code: 'ko', badge: 'KO', label: '한국어' },
  { code: 'zh-Hans', badge: '简中', label: '简体中文' },
  { code: 'zh-Hant', badge: '繁中', label: '繁體中文' },
  { code: 'id', badge: 'ID', label: 'Bahasa Indonesia' },
  { code: 'vi', badge: 'VI', label: 'Tiếng Việt' },
  { code: 'es', badge: 'ES', label: 'Español' },
  { code: 'pt-BR', badge: 'PT-BR', label: 'Português (Brasil)' },
  { code: 'ru', badge: 'RU', label: 'Русский' },
  { code: 'fr', badge: 'FR', label: 'Français' },
] as const

export type LangCode = typeof SUPPORTED_LANGS[number]['code']

const SUPPORTED_LANG_SET = new Set<string>(SUPPORTED_LANGS.map((l) => l.code))

function isSupportedLang(code: string): code is LangCode {
  return SUPPORTED_LANG_SET.has(code)
}

function matchSupportedLang(code: string): LangCode | null {
  return isSupportedLang(code) ? code : null
}

const LOCALE_LOADERS: Partial<Record<LangCode, () => Promise<{ default: TranslationDict }>>> = {
  th: () => import('./locales/th'),
  ja: () => import('./locales/ja'),
  ko: () => import('./locales/ko'),
  'zh-Hans': () => import('./locales/zh-Hans'),
  'zh-Hant': () => import('./locales/zh-Hant'),
  id: () => import('./locales/id'),
  vi: () => import('./locales/vi'),
  es: () => import('./locales/es'),
  'pt-BR': () => import('./locales/pt-BR'),
  ru: () => import('./locales/ru'),
  fr: () => import('./locales/fr'),
}

const localeCache = new Map<LangCode, TranslationDict>([['en', en]])

function detectBrowserLang(): LangCode {
  try {
    const rawList =
      typeof navigator !== 'undefined'
        ? navigator.languages?.length
          ? navigator.languages
          : navigator.language
            ? [navigator.language]
            : []
        : []

    for (const raw of rawList) {
      if (!raw) continue
      const normalized = raw.trim().replace(/_/g, '-')
      const lower = normalized.toLowerCase()

      const exact = SUPPORTED_LANGS.find((l) => l.code.toLowerCase() === lower)
      if (exact) return exact.code

      if (
        lower.startsWith('zh-hant') ||
        lower.startsWith('zh-tw') ||
        lower.startsWith('zh-hk') ||
        lower.startsWith('zh-mo')
      ) {
        const hit = matchSupportedLang('zh-Hant')
        if (hit) return hit
      }

      if (lower === 'zh' || lower.startsWith('zh-')) {
        const hit = matchSupportedLang('zh-Hans')
        if (hit) return hit
      }

      if (lower === 'pt' || lower.startsWith('pt-')) {
        const hit = matchSupportedLang('pt-BR')
        if (hit) return hit
      }

      const primary = lower.split('-')[0]
      if (isSupportedLang(primary)) return primary
    }
  } catch {
    /* ignore */
  }
  return 'en'
}

interface I18nContextValue {
  lang: LangCode
  setLang: (l: LangCode) => void
  t: (k: TranslationKey | string) => string
}

const I18nContext = createContext<I18nContextValue | null>(null)

const LEGACY_LANG_ALIASES: Record<string, string> = {
  'zh-CN': 'zh-Hans',
  'zh-TW': 'zh-Hant',
}

function readInitialLang(): LangCode {
  try {
    const saved = localStorage.getItem('tlr_lang')
    if (saved) {
      const normalized = LEGACY_LANG_ALIASES[saved] ?? saved
      if (isSupportedLang(normalized)) return normalized
    }
  } catch {
    /* ignore */
  }
  return detectBrowserLang()
}

export function I18nProvider({ children }: { children: ReactNode }) {
  const [lang, setLangState] = useState<LangCode>(readInitialLang)
  const [loadedDicts, setLoadedDicts] = useState<Partial<Record<LangCode, TranslationDict>>>(() => {
    const initial: Partial<Record<LangCode, TranslationDict>> = {}
    for (const [code, dict] of localeCache) {
      initial[code] = dict
    }
    return initial
  })

  useEffect(() => {
    document.documentElement.lang = lang
  }, [lang])

  useEffect(() => {
    if (localeCache.has(lang)) return
    const loader = LOCALE_LOADERS[lang]
    if (!loader) return
    let cancelled = false
    loader()
      .then((mod) => {
        localeCache.set(lang, mod.default)
        if (!cancelled) {
          setLoadedDicts((prev) => (prev[lang] === mod.default ? prev : { ...prev, [lang]: mod.default }))
        }
      })
      .catch((err) => {
        console.error(`[i18n] Failed to load locale "${lang}":`, err)
      })
    return () => {
      cancelled = true
    }
  }, [lang])

  const setLang = useCallback((next: LangCode) => {
    setLangState(next)
    try {
      localStorage.setItem('tlr_lang', next)
    } catch {
      /* ignore */
    }
  }, [])

  const activeDict = loadedDicts[lang] ?? localeCache.get(lang) ?? en

  const t = useCallback(
    (k: TranslationKey | string): string => {
      return (activeDict as Record<string, string>)[k] ?? (en as Record<string, string>)[k] ?? String(k)
    },
    [activeDict]
  )

  const value = useMemo(() => ({ lang, setLang, t }), [lang, setLang, t])

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>
}

export function useI18n() {
  const ctx = useContext(I18nContext)
  if (!ctx) throw new Error('useI18n must be used inside I18nProvider')
  return ctx
}
