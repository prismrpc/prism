/** Keep in sync with public/icon.svg. */
export function PrismMark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 48 48" className={className} aria-hidden="true">
      <clipPath id="prism-mark">
        <path d="M24 4 47 44H1Z" />
      </clipPath>
      <g clipPath="url(#prism-mark)">
        <path fill="#1b1035" d="M0 0h48v48H0z" />
        <path fill="#3a35c9" d="M0 0h13v48H0z" />
        <path fill="#1fa3b8" d="M13 0h8v48h-8z" />
        <path fill="#f0cf2e" d="M26 0h8v48h-8z" />
        <path fill="#d8352a" d="M34 0h14v48H34z" />
      </g>
    </svg>
  )
}
