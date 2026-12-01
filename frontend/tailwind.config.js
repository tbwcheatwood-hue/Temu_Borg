/** @type {import('tailwindcss').Config} */
export default {
  content: [
    "./index.html",
    "./src/**/*.{js,ts,jsx,tsx}",
  ],
  theme: {
    extend: {
      colors: {
        bg: "#0E0F12",
        copper: "#D97736",
        sage: "#6B8E6B",
        lavender: "#A78BFA",
        obsidian: "#0E0F12",
        charcoal: "#16181a",
        surface: "#1C1F23",
        border: "#272A30",
        muted: "#8A8F98",
      },
      fontFamily: {
        sans: ["Inter", "system-ui", "sans-serif"],
        mono: ["ui-monospace", "SFMono-Regular", "monospace"],
      },
    },
  },
  plugins: [],
}
