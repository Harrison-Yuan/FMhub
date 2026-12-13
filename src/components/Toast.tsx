import { useEffect, useState, useCallback, useRef } from "react";

interface ToastMsg {
  id: number;
  text: string;
  type: "error" | "info" | "success";
}

let toastId = 0;
let addToastFn: ((msg: Omit<ToastMsg, "id">) => void) | null = null;

export function toast(text: string, type: ToastMsg["type"] = "info") {
  addToastFn?.({ text, type });
}

export function ToastContainer() {
  const [messages, setMessages] = useState<ToastMsg[]>([]);
  const timersRef = useRef<Map<number, number>>(new Map());

  const add = useCallback((msg: Omit<ToastMsg, "id">) => {
    const id = ++toastId;
    setMessages((prev) => [...prev, { ...msg, id }]);
    const timerId = window.setTimeout(() => {
      timersRef.current.delete(id);
      setMessages((prev) => prev.filter((m) => m.id !== id));
    }, 4000);
    timersRef.current.set(id, timerId);
  }, []);

  useEffect(() => {
    addToastFn = add;
    return () => {
      addToastFn = null;
      for (const timerId of timersRef.current.values()) {
        clearTimeout(timerId);
      }
      timersRef.current.clear();
    };
  }, [add]);

  if (messages.length === 0) return null;

  return (
    <div className="fixed bottom-6 right-6 z-[9999] flex flex-col gap-2" style={{ maxWidth: 360 }}>
      {messages.map((m) => {
        const accentMap: Record<string, string> = {
          error: "var(--destructive)",
          success: "var(--green)",
          info: "var(--blue)",
        };
        return (
          <div
            key={m.id}
            className="animate-slide-up flex items-start gap-2.5 rounded-2xl px-4 py-3 text-[13px] font-medium shadow-xl"
            style={{
              background: "rgba(20,20,28,0.92)",
              border: "1px solid var(--border)",
              color: "var(--foreground)",
              backdropFilter: "blur(20px)",
              WebkitBackdropFilter: "blur(20px)",
              boxShadow: "0 24px 60px rgba(0,0,0,0.55)",
              lineHeight: 1.5,
            }}
          >
            <span
              className="mt-[6px] h-1.5 w-1.5 shrink-0 rounded-full"
              style={{ background: accentMap[m.type] || "var(--blue)" }}
            />
            {m.text}
          </div>
        );
      })}
    </div>
  );
}
