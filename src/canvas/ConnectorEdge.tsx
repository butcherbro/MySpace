import { useEffect, useRef, useState } from "react";
import {
  EdgeLabelRenderer,
  useInternalNode,
  type Edge,
  type EdgeProps,
  type InternalNode,
} from "@xyflow/react";
import type { CanvasConnectorArrowEnds } from "./canvas-types";
import { connectorEndpoints } from "./connector-geometry";
import { CONNECTOR_LABEL_MAX_CHARS, normalizeConnectorLabel } from "./connector-label";

export type ConnectorEdgeData = {
  colorToken: string;
  arrowEnds: CanvasConnectorArrowEnds;
  label: string | null;
  editing: boolean;
  onDoubleClick?: (id: string) => void;
  onContextMenu?: (id: string, x: number, y: number) => void;
  onLabelCommit?: (id: string, label: string | null) => void;
  onLabelCancel?: () => void;
};
export type ConnectorEdgeType = Edge<ConnectorEdgeData, "connector">;

function nodeRect(node: InternalNode) {
  return {
    x: node.internals.positionAbsolute.x,
    y: node.internals.positionAbsolute.y,
    width: node.measured.width ?? node.width ?? 0,
    height: node.measured.height ?? node.height ?? 0,
  };
}

interface ConnectorLabelEditorProps {
  initialValue: string;
  onCommit: (label: string | null) => void;
  onCancel: () => void;
}

function ConnectorLabelEditor({ initialValue, onCommit, onCancel }: ConnectorLabelEditorProps) {
  const [draft, setDraft] = useState(initialValue);
  const inputRef = useRef<HTMLInputElement>(null);
  const settledRef = useRef(false);

  useEffect(() => {
    const input = inputRef.current;
    if (!input) return;
    input.focus();
    input.select();
  }, []);

  const commit = () => {
    if (settledRef.current) return;
    settledRef.current = true;
    onCommit(normalizeConnectorLabel(draft));
  };

  const cancel = () => {
    if (settledRef.current) return;
    settledRef.current = true;
    onCancel();
  };

  return (
    <input
      ref={inputRef}
      type="text"
      className="connector-edge__input nodrag nopan"
      data-testid="connector-label-input"
      aria-label="Connector label"
      placeholder="Label…"
      value={draft}
      maxLength={CONNECTOR_LABEL_MAX_CHARS}
      size={Math.max(8, Math.min(28, [...draft].length + 2))}
      onChange={(event) => setDraft(event.target.value)}
      onPointerDown={(event) => event.stopPropagation()}
      onClick={(event) => event.stopPropagation()}
      onDoubleClick={(event) => event.stopPropagation()}
      onKeyDown={(event) => {
        event.stopPropagation();
        if (event.nativeEvent.isComposing) return;
        if (event.key === "Enter") {
          event.preventDefault();
          commit();
        } else if (event.key === "Escape") {
          event.preventDefault();
          cancel();
        }
      }}
      onBlur={commit}
    />
  );
}

/**
 * «Плавающая» связь: прямая, нацеленная в центр карточки-цели и обрезанная по
 * границам обеих карточек. Прямоугольники узлов читаются из живого хранилища
 * React Flow, поэтому линия и её подпись следуют за карточкой прямо во время
 * перетаскивания или изменения размера, а не только после сохранения.
 */
export function ConnectorEdge({ id, source, target, selected, data }: EdgeProps<ConnectorEdgeType>) {
  const from = useInternalNode(source);
  const to = useInternalNode(target);
  if (!from || !to || !data) return null;
  const segment = connectorEndpoints(nodeRect(from), nodeRect(to));
  // Карточки перекрываются — линии между границами нет, ничего не рисуем.
  if (!segment) return null;

  const path = `M ${segment.x1} ${segment.y1} L ${segment.x2} ${segment.y2}`;
  // Маркер объявлен внутри группы ребра: так он наследует CSS-переменную цвета
  // этой связи (маркер берёт стили от своего места в DOM, а не от линии).
  const headId = `connector-head-${id}`;
  const head = `url(#${headId})`;
  const midX = (segment.x1 + segment.x2) / 2;
  const midY = (segment.y1 + segment.y2) / 2;
  const hasLabel = data.label !== null && data.label.length > 0;

  return (
    <>
      <g
        className="connector-edge"
        data-testid="connector"
        data-connector-id={id}
        data-color-token={data.colorToken}
        data-arrow-ends={data.arrowEnds}
        onDoubleClick={(event) => {
          event.stopPropagation();
          data.onDoubleClick?.(id);
        }}
      >
        <defs>
          <marker
            id={headId}
            viewBox="0 0 10 10"
            refX="9"
            refY="5"
            markerWidth="12"
            markerHeight="12"
            markerUnits="userSpaceOnUse"
            orient="auto-start-reverse"
          >
            <path d="M 0 0 L 10 5 L 0 10 z" className="connector-edge__head" />
          </marker>
        </defs>
        <path d={path} className="connector-edge__hit" />
        <path
          d={path}
          className="connector-edge__line"
          markerEnd={data.arrowEnds === "none" ? undefined : head}
          markerStart={data.arrowEnds === "both" ? head : undefined}
        />
      </g>
      {(data.editing || hasLabel) && (
        <EdgeLabelRenderer>
          <div
            className={
              selected
                ? "connector-edge__label-anchor connector-edge__label-anchor--selected nodrag nopan"
                : "connector-edge__label-anchor nodrag nopan"
            }
            data-color-token={data.colorToken}
            style={{
              transform: `translate(-50%, -50%) translate(${midX}px, ${midY}px)`,
            }}
          >
            {data.editing ? (
              <ConnectorLabelEditor
                initialValue={data.label ?? ""}
                onCommit={(next) => data.onLabelCommit?.(id, next)}
                onCancel={() => data.onLabelCancel?.()}
              />
            ) : (
              <div
                className="connector-edge__label"
                data-testid="connector-label"
                data-connector-id={id}
                onDoubleClick={(event) => {
                  event.stopPropagation();
                  data.onDoubleClick?.(id);
                }}
                onContextMenu={(event) => {
                  event.preventDefault();
                  event.stopPropagation();
                  data.onContextMenu?.(id, event.clientX, event.clientY);
                }}
              >
                {data.label}
              </div>
            )}
          </div>
        </EdgeLabelRenderer>
      )}
    </>
  );
}
