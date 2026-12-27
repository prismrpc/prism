/**
 * The colour scale of the website (prism-landing-page/lib/spectrum.ts). Colour only ever means
 * "Prism had this in its cache". What it had to ask a provider for is drawn in ink.
 */
type Stop = [position: number, lightness: number, chroma: number, hue: number]

const STOPS: Stop[] = [
  [0, 0.27, 0.13, 294],
  [0.1, 0.37, 0.2, 288],
  [0.22, 0.47, 0.22, 267],
  [0.33, 0.62, 0.16, 240],
  [0.42, 0.71, 0.12, 200],
  [0.51, 0.72, 0.17, 153],
  [0.61, 0.85, 0.18, 120],
  [0.69, 0.89, 0.17, 100],
  [0.77, 0.77, 0.17, 64],
  [0.86, 0.61, 0.21, 31],
  [0.95, 0.46, 0.17, 25],
  [1, 0.34, 0.12, 22],
]

export const SPECTRUM = `linear-gradient(to right in oklch, ${STOPS.map(([at, l, c, h]) => `oklch(${l} ${c} ${h}) ${at * 100}%`).join(", ")})`
