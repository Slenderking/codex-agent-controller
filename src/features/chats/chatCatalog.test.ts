import { describe, expect, it } from "vitest";
import type { WorkspaceInfo } from "@/types";
import { groupChats, objectiveRequest, readChatPage } from "./chatCatalog";

describe("Codex chat catalog", () => {
  const context = {
    scratch: "C:\\Controller\\chat-files",
    projects: [{ id: "desktop-project", name: "Desktop project", roots: ["C:\\Code\\Example"] }],
    assignments: { explicitlyAssigned: "desktop-project" },
    projectless: ["unassigned"],
  };
  const thread = (id: string, cwd: string) => ({ id, title: id, cwd });

  it("uses project assignment, working folder and worktree parent while retaining original records", () => {
    const root = { id: "registered", path: "c:/code/example", name: "Example" } as WorkspaceInfo;
    const worktree = { id: "worktree", parentId: root.id, path: "C:/isolated/checkout" } as WorkspaceInfo;
    const chats = [
      thread("explicitlyAssigned", "C:/elsewhere"),
      thread("nested", "c:/code/example/source"),
      thread("worktreeThread", worktree.path),
      thread("unassigned", root.path),
      thread("scratch", context.scratch),
      thread("differentRoot", "c:/code/example-other"),
    ];
    const grouped = groupChats(context, [root, worktree], chats);
    expect(grouped.projects).toHaveLength(1);
    expect(grouped.projects[0].chats).toEqual(chats.slice(0, 3));
    expect(grouped.unassigned).toEqual(chats.slice(3));
  });

  it("pages only visible persistent conversations and preserves native IDs", () => {
    expect(readChatPage({ result: { nextCursor: "native-cursor", data: [
      { id: "native-id", name: "Existing title", preview: "First prompt", cwd: "C:/code" },
      { id: "temporary", ephemeral: true },
      { id: "internal", source: "subagent_memory_consolidation" },
    ] } })).toEqual({
      cursor: "native-cursor",
      chats: [{ id: "native-id", title: "Existing title", cwd: "C:/code" }],
    });
  });

  it("keeps temporary and chat-only folders in recents and omits unused desktop groups", () => {
    const transient = { id: "chat-context:0", name: "Chat folder", path: "C:/chat-folder" } as WorkspaceInfo;
    const fixture = { id: "older-import", name: "project",
      path: "C:/Windows/Temp/pr31-live-4144ba7c-d971-41bb-bc6d-fc32cdb7ca3d/project" } as WorkspaceInfo;
    const chats = [thread("local-chat", transient.path), thread("test-chat", fixture.path)];
    expect(groupChats({ ...context, temporaryRoot: "C:/Windows/Temp" }, [transient, fixture], chats)).toEqual({
      projects: [], unassigned: chats,
    });
  });

  it("uses native projects and native membership when Codex supplies them", () => {
    const controllerOnly = { id: "local", name: "Controller project", path: "C:/local" } as WorkspaceInfo;
    const assigned = { ...thread("native", "C:/other-folder"), projectId: "desktop-project" };
    const recent = thread("recent", controllerOnly.path);
    const grouped = groupChats({ ...context, nativeProjects: true }, [controllerOnly], [assigned, recent]);
    expect(grouped.projects.map((project) => project.chats)).toEqual([[assigned]]);
    expect(grouped.unassigned).toEqual([recent]);
  });
});

describe("in-chat objective requests", () => {
  it("recognizes an explicit directive while leaving ordinary questions with Codex", () => {
    expect(objectiveRequest("/goal Fix the failing test")).toBe("Fix the failing test");
    expect(objectiveRequest("Please start an autonomous run to finish migration")).toBe("finish migration");
    expect(objectiveRequest("What happens if I start an autonomous run?")).toBeNull();
    expect(objectiveRequest("Read the instructions in /goal.txt")).toBeNull();
  });
});
