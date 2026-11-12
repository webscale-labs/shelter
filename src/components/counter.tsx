"use client";

import { useState } from "react";
import { countUp } from "$/welcome";

export function Counter() {
  const [count, setCount] = useState(0);
  const updateCount = async () => {
      setCount(await countUp(count))
  }
  return (
    <button type="button" onClick={() => updateCount()}>
      Count: {count}
    </button>
  );
}
