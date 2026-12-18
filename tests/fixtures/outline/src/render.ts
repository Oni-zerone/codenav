import { PALETTE, Polygon, regular, ringArea } from "./shapes";

export function describe(shape: Polygon): string {
  return `${shape.name}: ${shape.corners()} corners, area ${shape.area().toFixed(2)}`;
}

export function hexagon(): string {
  const hex = regular("hexagon", 6, 1).moved(1, 1);
  return `${describe(hex)} in ${PALETTE.blue}, ring ${ringArea(2, 1)}`;
}
