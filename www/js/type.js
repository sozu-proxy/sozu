// Text in letters of one width, drawn on a canvas: the page on the river, the
// boards of the pavilion.

/** The rows of a text made of `[kind, text]`. A row holds `[kind, text, column]`. */
export function rowsOf(pieces, columns, indent = 2) {
  const rows = [[]];
  let column = 0;
  for (const [kind, text] of pieces)
    for (const [i, line] of text.replaceAll('\r', '').split('\n').entries()) {
      if (i) {
        rows.push([]);
        column = 0;
      }
      for (let rest = line; rest;) {
        if (column >= columns) {
          rows.push([]);
          column = indent; // the rest of a long line is set back
        }
        const part = rest.slice(0, columns - column);
        rows.at(-1).push([kind, part, column]);
        column += part.length;
        rest = rest.slice(part.length);
      }
    }
  while (rows.length && !rows.at(-1).length) rows.pop();
  return rows;
}

const BLOCKS = '▁▂▃▄▅▆▇█';
/** Where the strokes of a frame go from the middle of a cell. */
const STROKES = { '─': 'lr', '│': 'ud', '╭': 'rd', '╮': 'ld', '╰': 'ru', '╯': 'lu' };

/**
 * A grid of cells of `wide` by `line` pixels, whose corner is at `left`, `top`.
 * `put(text, column, row, ink, wash)` writes in it. The bars and the frames of
 * a terminal are drawn, because the font does not have them.
 */
export function grid(g, { left = 0, top = 0, wide, line, size = 0.84 }) {
  g.font = `500 ${line * size}px Kode`;
  g.textBaseline = 'middle';
  g.letterSpacing = '0px';
  const own = g.measureText('m').width;
  const squeeze = Math.min(1, wide / own);
  const letters = (text, x, y) => {
    g.save();
    g.translate(x, y);
    g.scale(squeeze, 1);
    g.letterSpacing = `${wide / squeeze - own}px`;
    g.fillText(text, 0, 0);
    g.restore();
  };
  const stroke = (way, x, y) => {
    const [cx, cy] = [x + wide / 2, y + line / 2];
    const end = { l: [x, cy], r: [x + wide, cy], u: [cx, y], d: [cx, y + line] };
    g.beginPath();
    g.moveTo(...end[way[0]]);
    g.quadraticCurveTo(cx, cy, ...end[way[1]]);
    g.stroke();
  };
  return {
    put(text, column, row, ink, wash) {
      const [x, y] = [left + column * wide, top + row * line];
      if (wash) {
        g.fillStyle = wash;
        g.beginPath();
        g.roundRect(x - 2, y + line * 0.05, text.length * wide + 1, line * 0.9, 7);
        g.fill();
      }
      g.fillStyle = g.strokeStyle = ink;
      g.lineWidth = Math.max(1.5, line * 0.05);
      let from = 0;
      for (let i = 0; i <= text.length; i++) {
        const c = text[i];
        const [bar, way] = [BLOCKS.indexOf(c), STROKES[c]];
        if (c !== undefined && bar < 0 && !way) continue;
        if (text.slice(from, i).trim()) letters(text.slice(from, i), x + from * wide, y + line / 2 + 1);
        from = i + 1;
        if (way) stroke(way, x + i * wide, y);
        else if (bar >= 0) {
          const height = (line * (bar + 1)) / 8;
          g.fillRect(x + i * wide, y + line - height, wide + 0.4, height + 0.4);
        }
      }
    },
  };
}
