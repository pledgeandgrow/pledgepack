// Types for what pledgepack lets a module import besides code.
// Use it with `/// <reference types="pledgepack/client" />`, or list
// "pledgepack/client" under compilerOptions.types.

interface ImportMetaEnv {
  readonly MODE: string;
  readonly DEV: boolean;
  readonly PROD: boolean;
  readonly SSR: boolean;
  readonly BASE_URL: string;
}

interface PledgeHot {
  /** What the previous version of this module left in `dispose`. */
  readonly data: Record<string, any>;
  accept(callback?: (module: any) => void): void;
  accept(dependency: string, callback: (module: any) => void): void;
  accept(dependencies: readonly string[], callback: (modules: any[]) => void): void;
  dispose(callback: (data: Record<string, any>) => void): void;
  prune(callback: () => void): void;
  decline(): void;
  invalidate(message?: string): void;
  on(event: string, callback: (payload: any) => void): void;
}

interface PledgeGlobOptions<Eager extends boolean = boolean> {
  /** Load the modules now instead of giving functions that load them. */
  eager?: Eager;
  /** The one export to take, for example `'default'`. */
  import?: string;
  /** For example `'?raw'` or `'?url'`. */
  query?: string | Record<string, string | number | boolean>;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
  /** Only while the dev server runs. */
  readonly hot?: PledgeHot;
  glob<T = any>(
    pattern: string | readonly string[],
    options: PledgeGlobOptions<true> & { eager: true },
  ): Record<string, T>;
  glob<T = any>(
    pattern: string | readonly string[],
    options?: PledgeGlobOptions<false>,
  ): Record<string, () => Promise<T>>;
}

// Class names of a CSS Module.
declare module '*.module.css' {
  const classes: { readonly [name: string]: string };
  export default classes;
}
declare module '*.module.scss' {
  const classes: { readonly [name: string]: string };
  export default classes;
}
declare module '*.module.sass' {
  const classes: { readonly [name: string]: string };
  export default classes;
}

// Stylesheets, imported for their effect on the page.
declare module '*.css' {}
declare module '*.scss' {}
declare module '*.sass' {}

// How to import a file: its text, its address, or its content as a data URL.
declare module '*?raw' {
  const text: string;
  export default text;
}
declare module '*?url' {
  const address: string;
  export default address;
}
declare module '*?inline' {
  const content: string;
  export default content;
}

// Files that become an address.
declare module '*.svg' {
  const address: string;
  export default address;
}
declare module '*.png' {
  const address: string;
  export default address;
}
declare module '*.jpg' {
  const address: string;
  export default address;
}
declare module '*.jpeg' {
  const address: string;
  export default address;
}
declare module '*.gif' {
  const address: string;
  export default address;
}
declare module '*.webp' {
  const address: string;
  export default address;
}
declare module '*.avif' {
  const address: string;
  export default address;
}
declare module '*.ico' {
  const address: string;
  export default address;
}
declare module '*.bmp' {
  const address: string;
  export default address;
}
declare module '*.woff' {
  const address: string;
  export default address;
}
declare module '*.woff2' {
  const address: string;
  export default address;
}
declare module '*.ttf' {
  const address: string;
  export default address;
}
declare module '*.otf' {
  const address: string;
  export default address;
}
declare module '*.eot' {
  const address: string;
  export default address;
}
declare module '*.mp3' {
  const address: string;
  export default address;
}
declare module '*.wav' {
  const address: string;
  export default address;
}
declare module '*.ogg' {
  const address: string;
  export default address;
}
declare module '*.mp4' {
  const address: string;
  export default address;
}
declare module '*.webm' {
  const address: string;
  export default address;
}
declare module '*.pdf' {
  const address: string;
  export default address;
}
declare module '*.txt' {
  const address: string;
  export default address;
}
declare module '*.webmanifest' {
  const address: string;
  export default address;
}

// Data files.
declare module '*.yaml' {
  const data: any;
  export default data;
}
declare module '*.yml' {
  const data: any;
  export default data;
}
declare module '*.toml' {
  const data: any;
  export default data;
}
declare module '*.csv' {
  const data: any;
  export default data;
}
declare module '*.tsv' {
  const data: any;
  export default data;
}
