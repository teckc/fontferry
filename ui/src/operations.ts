export type OperationKind =
    | "check-fonts"
    | "check-network"
    | "install-font"
    | "remove-font"
    | "rollback-font"
    | "set-automatic"
    | "save-source"
    | "save-schedule"
    | "save-version"
    | "check-app"
    | "install-app";
export type Operation = {
    kind: OperationKind;
    title: string;
    detail: string;
  };
