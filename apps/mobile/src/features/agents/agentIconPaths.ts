/**
 * The adapter marks' geometry, copied byte-for-byte from the desktop's
 * `apps/desktop-gpui/src/agents/view.rs`. A test reads that file
 * and compares every string here against it, so the two apps cannot drift.
 * Kept apart from the React component so the test runs without a native
 * runtime.
 */

/** Claude: four strokes at width 2 in a 16-unit box (`stroke="currentColor"`, round caps). */
export const CLAUDE_ICON = {
  viewBox: "0 0 16 16",
  path: "M8 1.5v13M1.5 8h13M3.4 3.4l9.2 9.2M12.6 3.4l-9.2 9.2",
  strokeWidth: 2,
} as const;

/**
 * Codex: the official OpenAI blossom, filled. The path fills its viewBox edge
 * to edge, so the desktop insets it ~14% about the viewBox's own centre; the
 * transform is the desktop's, verbatim.
 */
export const CODEX_ICON = {
  viewBox: "146.694 227.042 267.198 264.812",
  transform: "translate(280.293 359.448) scale(.86) translate(-280.293 -359.448)",
  path: "M249.176 323.434V298.276C249.176 296.158 249.971 294.569 251.825 293.509L302.406 264.381C309.29 260.409 317.5 258.555 325.973 258.555C357.75 258.555 377.877 283.185 377.877 309.399C377.877 311.253 377.877 313.371 377.611 315.49L325.178 284.771C322.001 282.919 318.822 282.919 315.645 284.771L249.176 323.434ZM367.283 421.415V361.301C367.283 357.592 365.694 354.945 362.516 353.092L296.048 314.43L317.763 301.982C319.617 300.925 321.206 300.925 323.058 301.982L373.639 331.112C388.205 339.586 398.003 357.592 398.003 375.069C398.003 395.195 386.087 413.733 367.283 421.412V421.415ZM233.553 368.452L211.838 355.742C209.986 354.684 209.19 353.095 209.19 350.975V292.718C209.19 264.383 230.905 242.932 260.301 242.932C271.423 242.932 281.748 246.641 290.49 253.26L238.321 283.449C235.146 285.303 233.555 287.951 233.555 291.659V368.455L233.553 368.452ZM280.292 395.462L249.176 377.985V340.913L280.292 323.436L311.407 340.913V377.985L280.292 395.462ZM300.286 475.968C289.163 475.968 278.837 472.259 270.097 465.64L322.264 435.449C325.441 433.597 327.03 430.949 327.03 427.239V350.445L349.011 363.155C350.865 364.213 351.66 365.802 351.66 367.922V426.179C351.66 454.514 329.679 475.965 300.286 475.965V475.968ZM237.525 416.915L186.944 387.785C172.378 379.31 162.582 361.305 162.582 343.827C162.582 323.436 174.763 305.164 193.563 297.485V357.861C193.563 361.571 195.154 364.217 198.33 366.071L264.535 404.467L242.82 416.915C240.967 417.972 239.377 417.972 237.525 416.915ZM234.614 460.343C204.689 460.343 182.71 437.833 182.71 410.028C182.71 407.91 182.976 405.792 183.238 403.672L235.405 433.863C238.582 435.715 241.763 435.715 244.938 433.863L311.407 395.466V420.622C311.407 422.742 310.612 424.331 308.758 425.389L258.179 454.519C251.293 458.491 243.083 460.343 234.611 460.343H234.614ZM300.286 491.854C332.329 491.854 359.073 469.082 365.167 438.892C394.825 431.211 413.892 403.406 413.892 375.073C413.892 356.535 405.948 338.529 391.648 325.552C392.972 319.991 393.766 314.43 393.766 308.87C393.766 271.003 363.048 242.666 327.562 242.666C320.413 242.666 313.528 243.723 306.644 246.109C294.725 234.457 278.307 227.042 260.301 227.042C228.258 227.042 201.513 249.815 195.42 280.004C165.761 287.685 146.694 315.49 146.694 343.824C146.694 362.362 154.638 380.368 168.938 393.344C167.613 398.906 166.819 404.467 166.819 410.027C166.819 447.894 197.538 476.231 233.024 476.231C240.172 476.231 247.058 475.173 253.943 472.788C265.859 484.441 282.278 491.854 300.286 491.854Z",
} as const;

/**
 * pi: pi.dev's favicon mark, filled, its three blocks joined into one path.
 * Solid blocks carry more ink than the blossom, so the inset is deeper.
 */
export const PI_ICON = {
  viewBox: "0 0 560 560",
  transform: "translate(280 280) scale(.76) translate(-280 -280)",
  path: "M420 280H280V140H0V0H420V280ZM560 560H420V280H560V560ZM140 560H0V140H140V280H280V420H140V560Z",
} as const;

/**
 * OpenCode: the brand mark — a frame with the solid block resting inside it,
 * scaled into a 24-unit box at the mark's own ratios. The brand draws that
 * block a half-tone under the frame; one fused silhouette would be a 90%-ink
 * blob that smudges at 12px, so the block keeps a half opacity instead.
 */
export const OPENCODE_ICON = {
  viewBox: "0 0 24 24",
  transform: "translate(12 12) scale(.78) translate(-12 -12)",
  frame: "M22 24H2V0h20zM17 4.8H7v14.4h10z",
  block: "M17 9.6H7v9.6h10z",
  blockOpacity: 0.5,
} as const;

/**
 * Freehand: Microsoft's brand glyph — the stylised pen mark from its favicon,
 * filled. It already sits inset within its 512-unit box, so the transform only
 * scales it up about the centre to read at the same weight as the other marks.
 */
export const FREEHAND_ICON = {
  viewBox: "0 0 512 512",
  transform: "translate(256 256) scale(1.12) translate(-256 -256)",
  path: "M144.48 320.96 Q138.94 322.57 133.89 319.79 Q128.85 317.01 127.24 311.48 Q125.63 305.94 128.41 300.89 Q131.19 295.84 136.72 294.25 Q159.71 287.53 185.64 270.45 Q193.69 265.15 201.54 259.19 Q202.69 239.12 203.73 215.12 Q203.87 211.9 203.94 210.29 Q204.02 208.67 204.15 205.64 Q205.41 177 206.27 162.67 Q206.36 161.16 206.53 158.1 Q207.97 132.97 211.33 121.05 Q217.83 97.98 233.78 85.52 Q248.19 74.3 266.21 74.92 Q284.55 75.54 297.68 88.19 Q307.99 98.12 312.94 114.07 Q323.08 146.85 302.17 186.96 Q285.01 219.9 253.16 251.2 Q252.34 267.19 251.62 278.19 Q251.18 284.9 250.69 291.29 Q261.23 287.11 272.76 283.31 Q316.55 268.9 369.51 261.57 Q375.21 260.79 379.8 264.26 Q384.39 267.74 385.18 273.45 Q385.96 279.15 382.49 283.74 Q379.01 288.34 373.31 289.13 Q331.28 294.93 295.25 305.5 Q269.05 313.18 247.8 322.83 Q245.44 344.39 242.41 360.93 Q237.72 386.4 232.21 399.96 Q225.47 416.56 213.48 426.29 Q199.06 438.02 181.68 437.02 Q169.08 436.29 160.13 428.85 Q146.49 417.55 147.18 396.58 Q147.71 380.35 156.11 363.72 Q165.44 345.27 184.68 329.02 Q190.46 324.14 196.98 319.54 Q198.11 308.69 199.17 295.02 Q171.29 313.13 144.48 320.96 Z M255.2 207.55 Q259.84 201.82 264 196.04 Q282.02 170.92 287.03 149.53 Q289.15 140.49 288.54 133.02 Q287.83 124.41 284.23 116.74 Q282.29 112.57 279.74 109.78 Q273.78 103.23 269.15 107.19 Q263.56 111.97 260.02 128.95 Q258.63 135.62 257.91 149.5 Q257.85 150.7 257.81 151.29 L257.28 161.8 L256.66 174.53 Q256.17 184.94 255.28 205.78 Q255.24 206.7 255.2 207.55 Z M191.14 361.36 Q182.08 371.78 178.06 383.03 Q175.58 389.98 175.08 395.73 Q174.75 399.54 175.44 402.8 Q176.02 405.52 176.84 406.12 Q177.11 405.94 177.5 405.54 Q179.18 403.84 181.07 399.86 Q183.65 394.4 185.78 386.6 Q188.27 377.54 191.14 361.36 Z",
} as const;

/** Any other adapter: a stroked face — outline circle, two filled eyes, a mouth line. */
export const GENERIC_ICON = {
  viewBox: "0 0 16 16",
  face: { cx: 8, cy: 8, r: 5.5 },
  eyes: [{ cx: 6, cy: 7, r: 0.8 }, { cx: 10, cy: 7, r: 0.8 }],
  mouth: "M5.5 10h5",
  strokeWidth: 1.35,
} as const;

/** The desktop `Icon` set's `pin` (Bootstrap Icons, redrawn as a 1.4 stroke), 16-unit box. */
export const PIN_ICON = {
  viewBox: "0 0 16 16",
  paths: [
    "M4.75 1.25h6.5c0 .95-.55 1.5-1.25 1.9V6.9c1.2.7 2.25 1.6 2.25 2.85h-8.5c0-1.25 1.05-2.15 2.25-2.85V3.15c-.7-.4-1.25-.95-1.25-1.9Z",
    "M8 9.75v4.75",
  ],
  strokeWidth: 1.4,
} as const;

export function isClaudeAdapter(adapterId: string): boolean {
  return adapterId === "claude-code";
}

export function isCodexAdapter(adapterId: string): boolean {
  return adapterId === "codex";
}

export function isPiAdapter(adapterId: string): boolean {
  return adapterId === "pi";
}

export function isOpencodeAdapter(adapterId: string): boolean {
  return adapterId === "opencode";
}

export function isFreehandAdapter(adapterId: string): boolean {
  return adapterId === "freehand";
}
