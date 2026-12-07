/**
 * Inika, the body face, has only old-style figures: they sit at x-height, so the number of a
 * label such as "Group 2" reads as tiny. This shows the digits of `children` in Roboto Slab's
 * lining figures and leaves the rest of the text in the surrounding face. One wrapping span keeps
 * the text a single flex item, so a flex parent's gap never opens inside it.
 */
export function LiningFigures({ children }: { children: string }) {
  return (
    <span>
      {children.split(/(\d+)/).map((part, index) =>
        index % 2 === 1 ? <span key={index} className="font-display">{part}</span> : part,
      )}
    </span>
  );
}
